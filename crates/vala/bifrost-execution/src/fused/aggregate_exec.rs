//! [`FusedScalarAggregateExec`]: zero-group-key scalar aggregate operator over
//! prepared Vortex tiles.
//!
//! Each execution owns fresh accumulator state, reusable `<=1,024`-value tile
//! scratch, and a query-owned [`super::memory::FusedReservation`]. When
//! [`super::work_diagnostics_enabled`] is `false`, zero work-diagnostic counter
//! state is allocated or registered on the operator's `MetricsSet`.

use std::any::Any;
use std::borrow::Cow;
use std::fmt::{self, Debug, Formatter};
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use arrow::datatypes::DataType;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfig};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::logical_expr::Operator;
use datafusion::physical_expr::expressions::{BinaryExpr, CastExpr, Column, Literal};
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use datafusion::scalar::ScalarValue;
use futures_util::StreamExt as _;
use object_store::ObjectStore;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;
use vortex::array::aggregate_fn::fns::sum_i128::SumI128;
use vortex::array::aggregate_fn::{AggregateFnVTableExt as _, EmptyOptions};
use vortex::array::arrays::bool::BoolArrayExt as _;
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::filter::FilterArraySlotsExt as _;
use vortex::array::arrays::masked::MaskedArraySlotsExt as _;
use vortex::array::arrays::runend::RunEndArraySlotsExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{
    BoolArray, Chunked, ChunkedArray, Constant, DecimalArray, Dict, Extension, ExtensionArray,
    Filter, Masked, Primitive, PrimitiveArray, RunEnd, Slice, StructArray, VarBinViewArray,
};
use vortex::array::dtype::{DType, FieldPath, PType};
use vortex::array::scalar::{DecimalValue, Scalar};
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _};
use vortex::encodings::fastlanes::is_preparable_packed_primitive;
use vortex::expr::stats::{Precision as VortexPrecision, Stat};
use vortex::layout::{LayoutReaderContext, LayoutRef};
use vortex::mask::Mask;
use vortex::session::VortexSession;
use vortex_datafusion::{VortexAccessPlan, VortexScanBatch, VortexSource};

use crate::diagnostics::{
    BYTES_READ_METRIC, FILES_OPENED_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
};
use crate::vortex_scan::morsel::{Morsel, MorselScheduler, RunningClaim, file_scanned_bytes};
use crate::vortex_scan::vector::unwrap_shared;
use crate::vortex_scan::{WorkerScanCursor, partitionable_file_rows};

use super::aggregate::output::emit_scalar_batch;
use super::aggregate::{ScalarAggAccumulator, ScalarAggState};
use super::memory::{
    CancelOnDropGuard, FusedReservation, RetainedBatchStream, abort_and_drain_join_set,
};
use super::scan::{
    MIN_SCRATCH_RESERVATION_BYTES, ScalarScanBatchCtx, TypedTileScratch, WorkDiagnosticCounts,
    consume_scan_batch, reserve_high_water,
};
use super::spec::{AggregateOutputMode, FusedScalarSpec, ScalarAggKind};
use super::top_k_scan::coalesce_full_file_ranges;
use super::{
    GENERIC_DECODE_SPANS_METRIC, PREPARED_TILES_CONSUMED_METRIC, work_diagnostics_enabled,
};

/// Fused scalar (zero-group-key) physical aggregate operator over
/// [`VortexSource`] using [`vortex::encodings::fastlanes::PreparedPrimitive`]
/// tiles.
///
/// Supports `Single`, `Partial` (distributed follower / remote Oracle worker),
/// and `Final` output modes with fresh per-execution state, cancellation checks
/// across async reads and granules, and governed memory settlement on drop.
pub struct FusedScalarAggregateExec {
    /// Immutable physical specification for this scalar aggregate.
    spec: Arc<FusedScalarSpec>,
    /// DataFusion physical plan properties (single output partition, final emission).
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry.
    metrics: ExecutionPlanMetricsSet,
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed`'s pre-order
    /// `MetricsCollector` and leader `rewrite_distributed_plan_with_metrics`
    /// observe the exact node count of the serialized stage plan.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
    /// Execution-wide worker-concurrency gate shared across `Partial`
    /// partitions when `active_partitions > target_partitions`, preventing
    /// `P x W` nested worker multiplication.
    partial_worker_sem: Arc<OnceLock<Arc<Semaphore>>>,
}

impl FusedScalarAggregateExec {
    /// Constructs a new [`FusedScalarAggregateExec`] from `spec`.
    #[must_use]
    pub(crate) fn from_spec(spec: FusedScalarSpec) -> Self {
        let partition_count = match spec.output_mode {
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
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: None,
            partial_worker_sem: Arc::new(OnceLock::new()),
        }
    }

    /// Retains the original unexecuted child subtree solely to preserve the
    /// pre-order node count for `datafusion-distributed` stage metric folding.
    #[must_use]
    pub(crate) fn with_metric_topology_child(mut self, child: Arc<dyn ExecutionPlan>) -> Self {
        self.metric_topology_child = Some(child);
        self
    }

    /// Returns the underlying [`FileScanConfig`] for
    /// Oracle's `OracleQueryScanStats`.
    #[inline]
    #[must_use]
    pub fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns the pushed predicate retained on the fused `VortexSource`, if any.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn vortex_source_predicate(
        &self,
    ) -> Option<&Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
        self.spec.vortex_source.predicate()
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
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            partial_worker_sem: Arc::new(OnceLock::new()),
        })
    }
}

impl Debug for FusedScalarAggregateExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FusedScalarAggregateExec")
            .field("mode", &self.spec.output_mode)
            .field("aggs", &self.spec.aggs.len())
            .field("needed_cols", &self.spec.needed_scan_cols.len())
            .field("has_filter", &self.spec.has_filter)
            .finish_non_exhaustive()
    }
}

impl DisplayAs for FusedScalarAggregateExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "FusedScalarAggregateExec: mode={:?}, aggs={}, cols={}, filter={}",
            self.spec.output_mode,
            self.spec.aggs.len(),
            self.spec.needed_scan_cols.len(),
            self.spec.has_filter,
        )
    }
}

impl ExecutionPlan for FusedScalarAggregateExec {
    fn name(&self) -> &'static str {
        "FusedScalarAggregateExec"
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
                    "FusedScalarAggregateExec expected {expected} children, got {actual}"
                )));
            }
        };
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child,
            partial_worker_sem: Arc::new(OnceLock::new()),
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
            partial_worker_sem: Arc::new(OnceLock::new()),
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
                "FusedScalarAggregateExec partition {partition} out of bounds for {partition_count} partitions"
            )));
        }

        let spec = Arc::clone(&self.spec);
        let schema = Arc::clone(&spec.output_schema);
        let baseline = BaselineMetrics::new(&self.metrics, partition);
        let partition_filter =
            (spec.output_mode == AggregateOutputMode::Partial).then_some(partition);
        let partial_worker_sem = Arc::clone(&self.partial_worker_sem);

        // Allocate work-diagnostic counters ONLY when explicitly opted in via
        // `WYRD_ORACLE_WORK_DIAGNOSTICS=1` (or scoped test capture).
        let work_diag = work_diagnostics_enabled().then(|| WorkDiagnosticCounts {
            prepared_tiles_consumed: MetricBuilder::new(&self.metrics)
                .counter(PREPARED_TILES_CONSUMED_METRIC, partition),
            generic_decode_spans: MetricBuilder::new(&self.metrics)
                .counter(GENERIC_DECODE_SPANS_METRIC, partition),
        });
        let v2_metrics_set = work_diag.is_some().then(|| self.metrics.clone());
        let input_rows = MetricBuilder::new(&self.metrics).counter("input_rows", partition);
        let physical_input_rows = input_rows.clone();
        let substrate = ScalarSubstrateMetrics {
            files_opened: MetricBuilder::new(&self.metrics).counter(FILES_OPENED_METRIC, partition),
            scans_built: MetricBuilder::new(&self.metrics).counter(SCANS_BUILT_METRIC, partition),
            segments_scanned: MetricBuilder::new(&self.metrics)
                .counter(SEGMENTS_SCANNED_METRIC, partition),
            bytes_read: MetricBuilder::new(&self.metrics).counter(BYTES_READ_METRIC, partition),
            input_rows,
        };

        let fut = async move {
            let _timer = baseline.elapsed_compute().timer();
            let (batch, output_reservation) = execute_scalar_scan(
                spec,
                context,
                partition_filter,
                partial_worker_sem,
                work_diag,
                substrate,
            )
            .await?;
            let emitted_rows = batch.num_rows();
            if let Some(metrics_set) = &v2_metrics_set {
                MetricBuilder::new(metrics_set)
                    .counter(
                        crate::diagnostics::v2_metrics::EXEC_PHYSICAL_INPUT_ROWS,
                        partition,
                    )
                    .add(physical_input_rows.value());
                MetricBuilder::new(metrics_set)
                    .counter(crate::diagnostics::v2_metrics::EXEC_EMITTED_ROWS, partition)
                    .add(emitted_rows);
            }
            baseline.record_output(emitted_rows);
            Ok((batch, output_reservation))
        };

        Ok(Box::pin(RetainedBatchStream::from_single(schema, fut)))
    }
}

/// Builds a [`FileScanConfig`] restricted to `partition_filter` when in
/// `Partial` mode while preserving original `file_groups` indices for
/// [`VortexSource::open_scan_batches`] metrics and partition accounting.
fn scoped_file_scan_config(
    config: &FileScanConfig,
    partition_filter: Option<usize>,
) -> Cow<'_, FileScanConfig> {
    let Some(target_group) = partition_filter else {
        return Cow::Borrowed(config);
    };
    let mut scoped = config.clone();
    for (idx, fg) in scoped.file_groups.iter_mut().enumerate() {
        if idx != target_group {
            *fg = FileGroup::new(Vec::new());
        }
    }
    Cow::Owned(scoped)
}

/// Substrate diagnostic counter handles emitted by [`FusedScalarAggregateExec`].
#[derive(Clone)]
struct ScalarSubstrateMetrics {
    /// Storage files opened across scalar scan workers.
    files_opened: datafusion::physical_plan::metrics::Count,
    /// Physical scans built across scalar scan workers.
    scans_built: datafusion::physical_plan::metrics::Count,
    /// Column segments scanned across scalar scan workers.
    segments_scanned: datafusion::physical_plan::metrics::Count,
    /// Scheduled storage bytes scanned across scalar scan workers.
    bytes_read: datafusion::physical_plan::metrics::Count,
    /// Actual physical input rows scanned across scalar scan workers.
    input_rows: datafusion::physical_plan::metrics::Count,
}

/// Shared immutable state handed to every spawned scalar aggregate worker.
struct ScalarWorkerShared {
    /// Immutable scalar aggregate specification.
    spec: Arc<FusedScalarSpec>,
    /// Object store backing the scanned Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Pre-narrowed per-file scans (each carrying one coalesced
    /// [`VortexAccessPlan`] covering all mixed zones of that file) popped once
    /// per file so `MorselScheduler` never splits disjoint mixed zones into
    /// per-zone file opens.
    narrowed_files: Mutex<Vec<(usize, PartitionedFile)>>,
    /// Work-stealing morsel scheduler shared across all workers for fallback
    /// and ordinary scans.
    scheduler: Option<Arc<MorselScheduler>>,
    /// Execution-local child cancellation token (cancelled on outer attempt
    /// cancellation, sibling worker failure, or coordinator stream drop).
    cancel: CancellationToken,
    /// Optional work-diagnostic counters.
    work_diag: Option<WorkDiagnosticCounts>,
    /// Substrate diagnostic counter handles.
    substrate: ScalarSubstrateMetrics,
    /// Query-owned DataFusion memory pool.
    pool: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
}

impl ScalarWorkerShared {
    /// Pops one pre-narrowed file from the shared queue without holding the
    /// lock across any `.await` point.
    fn pop_narrowed_file(&self) -> Option<(usize, PartitionedFile)> {
        self.narrowed_files
            .lock()
            .ok()
            .and_then(|mut guard| guard.pop())
    }
}

/// Computes `(worker_budget, needs_cross_partition_gate)` for one execution of
/// [`FusedScalarAggregateExec`] so `Partial` partitions share one
/// execution-wide worker budget `target_partitions` instead of multiplying
/// `P x W` nested workers.
///
/// When `active_partitions <= target_partitions`, distributes `target_partitions`
/// evenly across the non-empty file groups (their budgets sum to
/// `target_partitions`). When `active_partitions > target_partitions`, assigns
/// `1` worker per partition and enables the shared execution-wide semaphore so
/// at most `target_partitions` workers run concurrently.
fn resolve_worker_budget(
    spec: &FusedScalarSpec,
    partition_filter: Option<usize>,
    target_partitions: usize,
) -> (usize, bool) {
    let Some(target_group) = partition_filter else {
        return (target_partitions, false);
    };
    let mut active_partitions = 0_usize;
    let mut active_ordinal = 0_usize;
    for (idx, fg) in spec.file_scan_config.file_groups.iter().enumerate() {
        if !fg.files().is_empty() {
            if idx == target_group {
                active_ordinal = active_partitions;
            }
            active_partitions += 1;
        }
    }
    let active = active_partitions.max(1);
    if active > target_partitions {
        return (1, true);
    }
    let base = target_partitions / active;
    let extra = usize::from(active_ordinal < target_partitions % active);
    (base + extra, false)
}

/// Acquires one permit from the execution-wide `Partial` worker semaphore while
/// honoring `cancel`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires before a permit is
/// granted or if the semaphore is closed.
async fn acquire_partial_worker_permit(
    sem_slot: &OnceLock<Arc<Semaphore>>,
    target_partitions: usize,
    cancel: &CancellationToken,
) -> DataFusionResult<OwnedSemaphorePermit> {
    let sem = Arc::clone(sem_slot.get_or_init(|| Arc::new(Semaphore::new(target_partitions))));
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(DataFusionError::Execution("query cancelled".to_owned())),
        res = sem.acquire_owned() => res.map_err(|_| {
            DataFusionError::Execution("FusedScalarAggregateExec worker gate closed".to_owned())
        }),
    }
}

/// Estimates the byte footprint of the single-row Arrow
/// [`arrow::record_batch::RecordBatch`] emitted for `spec` and `states` before
/// Arrow builders allocate buffers.
fn estimate_output_batch_bytes(spec: &FusedScalarSpec, states: &[ScalarAggState]) -> usize {
    let fixed_cols = spec.output_schema.fields().len().saturating_mul(64);
    let byte_payloads: usize = states
        .iter()
        .map(|s| match s {
            ScalarAggState::MinBytes(Some(b)) | ScalarAggState::MaxBytes(Some(b)) => b.len(),
            _ => 0,
        })
        .sum();
    fixed_cols.saturating_add(byte_payloads)
}

/// Pre-admits the output [`arrow::record_batch::RecordBatch`] estimate on a
/// dedicated [`FusedReservation`], emits the single-row scalar batch, and
/// refines the reservation to the exact `batch.get_array_memory_size()` so the
/// caller can retain it through stream completion or drop.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` cannot admit the
/// output batch, or any Arrow emission error.
fn emit_reserved_scalar_batch(
    spec: &FusedScalarSpec,
    states: &[ScalarAggState],
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<(arrow::record_batch::RecordBatch, FusedReservation)> {
    let mut output_reservation = FusedReservation::new("FusedScalarAggregateExec[output]", pool);
    output_reservation.sync_exact(estimate_output_batch_bytes(spec, states))?;
    let batch = emit_scalar_batch(&spec.output_schema, &spec.aggs, spec.output_mode, states)?;
    output_reservation.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, output_reservation))
}

/// Pre-admits the exact initial accumulator reservation against `pool` BEFORE
/// constructing an empty [`ScalarAggAccumulator`], emits the empty-input
/// single-row scalar result batch, and returns the emitted batch paired with
/// its retained output [`FusedReservation`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` cannot admit the
/// initial accumulator state vector or emitted output batch, or any Arrow
/// emission error.
fn emit_empty_scalar_batch(
    spec: &FusedScalarSpec,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<(arrow::record_batch::RecordBatch, FusedReservation)> {
    let initial_acc_bytes = spec.aggs.len().saturating_mul(size_of::<ScalarAggState>());
    let mut empty_reservation = FusedReservation::new("FusedScalarAggregateExec[empty]", pool);
    empty_reservation.sync_exact(initial_acc_bytes)?;
    let empty_acc = ScalarAggAccumulator::new(&spec.aggs);
    empty_reservation.sync_exact(empty_acc.allocated_bytes())?;
    let (batch, output_reservation) = emit_reserved_scalar_batch(spec, empty_acc.states(), pool)?;
    drop(empty_acc);
    drop(empty_reservation);
    Ok((batch, output_reservation))
}

/// Returns `true` when `array` is already handled natively by `scan.rs`'s
/// borrowed `Primitive` or `PreparedPrimitive` paths without needing
/// normalization.
fn is_native_scalar_prim_encoding(array: &VortexArrayRef) -> bool {
    let mut cur = unwrap_shared(array.clone());
    loop {
        if let Some(ext) = cur.as_opt::<Extension>()
            && ext.storage_array().dtype().is_primitive()
        {
            cur = unwrap_shared(ext.storage_array().clone());
            continue;
        }
        if let Some(slice) = cur.as_opt::<Slice>() {
            cur = unwrap_shared(slice.child().clone());
            continue;
        }
        break;
    }
    cur.as_opt::<Primitive>().is_some()
        || cur.as_opt::<Constant>().is_some()
        || is_preparable_packed_primitive(&cur)
}

/// Returns the integer [`PType`] if `dtype` is an integer primitive or
/// primitive-backed temporal extension type supported by `scan.rs`'s typed
/// primitive paths.
fn scalar_integer_storage_ptype(dtype: &DType) -> Option<PType> {
    let inner = match dtype {
        DType::Extension(ext) => ext.storage_dtype(),
        other => other,
    };
    match inner {
        DType::Primitive(
            ptype @ (PType::I8
            | PType::I16
            | PType::I32
            | PType::I64
            | PType::U8
            | PType::U16
            | PType::U32
            | PType::U64),
            _,
        ) => Some(*ptype),
        _ => None,
    }
}

/// Estimates conservative temporary decode peak bytes for executing `field`
/// into a canonical [`PrimitiveArray`] of `out_ptype`, peeling outer `Shared`,
/// `Slice`, `Extension`, `Masked`, and `Filter` wrappers before inspecting
/// actual `Dict` and `RunEnd` child widths.
fn estimate_field_decode_peak_bytes(field: &VortexArrayRef, out_ptype: PType) -> usize {
    let out_bytes = field
        .len()
        .saturating_mul(out_ptype.byte_width())
        .saturating_add(field.len().div_ceil(8));
    let mut cur = unwrap_shared(field.clone());
    loop {
        if let Some(slice_arr) = cur.as_opt::<Slice>() {
            cur = unwrap_shared(slice_arr.child().clone());
            continue;
        }
        if let Some(ext) = cur.as_opt::<Extension>() {
            cur = unwrap_shared(ext.storage_array().clone());
            continue;
        }
        if let Some(masked) = cur.as_opt::<Masked>() {
            cur = unwrap_shared(masked.child().clone());
            continue;
        }
        if let Some(filtered) = cur.as_opt::<Filter>() {
            cur = unwrap_shared(filtered.child().clone());
            continue;
        }
        break;
    }
    if let Some(dict_arr) = cur.as_opt::<Dict>() {
        let code_width = match dict_arr.codes().dtype() {
            DType::Primitive(p, _) => p.byte_width(),
            _ => size_of::<u64>(),
        };
        let codes_bytes = dict_arr
            .codes()
            .len()
            .saturating_mul(code_width)
            .saturating_add(dict_arr.codes().len().div_ceil(8));
        let values_bytes = dict_arr
            .values()
            .len()
            .saturating_mul(out_ptype.byte_width())
            .saturating_add(dict_arr.values().len().div_ceil(8));
        return codes_bytes
            .saturating_add(values_bytes)
            .saturating_add(out_bytes);
    }
    if let Some(ree) = cur.as_opt::<RunEnd>() {
        let ends_width = match ree.ends().dtype() {
            DType::Primitive(p, _) => p.byte_width(),
            _ => size_of::<u64>(),
        };
        let ends_bytes = ree.ends().len().saturating_mul(ends_width);
        let values_bytes = ree
            .values()
            .len()
            .saturating_mul(out_ptype.byte_width())
            .saturating_add(ree.values().len().div_ceil(8));
        return ends_bytes
            .saturating_add(values_bytes)
            .saturating_add(out_bytes);
    }
    out_bytes.saturating_mul(2)
}

/// Normalizes non-FastLanes integer/temporal fields inside a canonical Vortex
/// `StructArray` into `PrimitiveArray`s, pre-admitting retained and decode-peak
/// bytes on `norm_res` before executing.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `norm_res` cannot admit
/// the normalized buffers or decode peak, or [`DataFusionError::External`] if
/// Vortex array execution fails.
fn normalize_scalar_vortex_struct(
    struct_arr: &vortex::array::ArrayView<'_, vortex::array::arrays::Struct>,
    spec: &FusedScalarSpec,
    ctx: &mut ExecutionCtx,
    norm_res: &mut FusedReservation,
    cumulative_retained: &mut usize,
) -> DataFusionResult<Option<VortexArrayRef>> {
    let mut needs_norm = false;
    let mut chunk_retained = 0_usize;
    let mut peak_decode_extra = 0_usize;
    for &col_idx in &spec.needed_scan_cols {
        let field = struct_arr.unmasked_field(col_idx);
        if let Some(ptype) = scalar_integer_storage_ptype(field.dtype())
            && !is_native_scalar_prim_encoding(field)
        {
            needs_norm = true;
            let col_retained = field
                .len()
                .saturating_mul(ptype.byte_width())
                .saturating_add(field.len().div_ceil(8));
            let col_peak = estimate_field_decode_peak_bytes(field, ptype);
            chunk_retained = chunk_retained.saturating_add(col_retained);
            peak_decode_extra = peak_decode_extra.max(col_peak.saturating_sub(col_retained));
        }
    }
    if !needs_norm {
        return Ok(None);
    }
    let num_fields = struct_arr.struct_fields().nfields();
    let struct_vec_bytes = num_fields.saturating_mul(size_of::<VortexArrayRef>());
    chunk_retained = chunk_retained.saturating_add(struct_vec_bytes);
    let next_retained = cumulative_retained.saturating_add(chunk_retained);
    let peak_bytes = next_retained.saturating_add(peak_decode_extra);
    norm_res.sync(peak_bytes)?;

    let mut new_fields: Vec<VortexArrayRef> = Vec::with_capacity(num_fields);
    for col_idx in 0..num_fields {
        let field = struct_arr.unmasked_field(col_idx);
        if spec.needed_scan_cols.contains(&col_idx)
            && scalar_integer_storage_ptype(field.dtype()).is_some()
            && !is_native_scalar_prim_encoding(field)
        {
            let prim_source = if matches!(field.dtype(), DType::Extension(_)) {
                let ext = field
                    .clone()
                    .execute::<ExtensionArray>(ctx)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                ext.storage_array().clone()
            } else {
                field.clone()
            };
            let prim = prim_source
                .execute::<PrimitiveArray>(ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            new_fields.push(prim.into_array());
        } else {
            new_fields.push(field.clone());
        }
    }
    let validity = struct_arr
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let rebuilt = StructArray::try_new(
        struct_arr.names().clone(),
        new_fields,
        struct_arr.len(),
        validity,
    )
    .map_err(|e| DataFusionError::External(Box::new(e)))?;
    *cumulative_retained = next_retained;
    let _ = norm_res.sync_exact(*cumulative_retained);
    Ok(Some(rebuilt.into_array()))
}

/// Normalizes any non-FastLanes integer/temporal column (such as `Dict`,
/// `RunEnd`, `DateTimeParts`, `Filter`, `Masked`, `ALP`, `Pco`, `Delta`,
/// `ZigZag`, `Sequence`, or `Sparse`) inside a `StructArray` (including outer
/// `Slice` or `Chunked` wrappers) into a canonical Vortex [`PrimitiveArray`]
/// so `consume_scan_batch` consumes it through its zero-Arrow
/// borrowed-primitive path (`generic_decode_spans == 0`) without crossing into
/// Arrow conversion.
///
/// Pre-admits all `Vec` headers, cumulative sibling-chunk retained bytes, and
/// child-width decode peak bytes against the dedicated `norm_res` reservation
/// BEFORE allocating or executing, and updates `cumulative_retained` with all
/// live normalized bytes retained in the returned chunk.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `norm_res` cannot admit
/// the normalized buffers or decode peak, or [`DataFusionError::External`] if
/// Vortex array execution fails.
fn normalize_scalar_vortex_chunk(
    chunk: VortexArrayRef,
    spec: &FusedScalarSpec,
    ctx: &mut ExecutionCtx,
    norm_res: &mut FusedReservation,
    cumulative_retained: &mut usize,
) -> DataFusionResult<(VortexArrayRef, bool)> {
    if chunk.is_empty() {
        return Ok((chunk, false));
    }
    let unwrapped = unwrap_shared(chunk.clone());

    if let Some(chunked) = unwrapped.as_opt::<Chunked>() {
        let nchunks = chunked.nchunks();
        let vec_bytes = nchunks.saturating_mul(size_of::<VortexArrayRef>());
        let prev_retained = *cumulative_retained;
        *cumulative_retained = cumulative_retained.saturating_add(vec_bytes);
        norm_res.sync(*cumulative_retained)?;
        let mut any_changed = false;
        let mut new_chunks: Vec<VortexArrayRef> = Vec::with_capacity(nchunks);
        for child in chunked.iter_chunks() {
            let (norm_child, child_changed) = normalize_scalar_vortex_chunk(
                child.clone(),
                spec,
                ctx,
                norm_res,
                cumulative_retained,
            )?;
            any_changed |= child_changed;
            new_chunks.push(norm_child);
        }
        if !any_changed {
            drop(new_chunks);
            *cumulative_retained = prev_retained;
            let _ = norm_res.sync_exact(*cumulative_retained);
            return Ok((chunk, false));
        }
        let rebuilt = ChunkedArray::try_new(new_chunks, chunked.dtype().clone())
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return Ok((rebuilt.into_array(), true));
    }

    if let Some(slice_arr) = unwrapped.as_opt::<Slice>() {
        let range = slice_arr.slice_range().clone();
        let (norm_child, changed) = normalize_scalar_vortex_chunk(
            slice_arr.child().clone(),
            spec,
            ctx,
            norm_res,
            cumulative_retained,
        )?;
        if !changed {
            return Ok((chunk, false));
        }
        let re_sliced = norm_child
            .slice(range)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return Ok((re_sliced, true));
    }

    let Some(struct_arr) = unwrapped.as_opt::<vortex::array::arrays::Struct>() else {
        return Ok((chunk, false));
    };
    match normalize_scalar_vortex_struct(&struct_arr, spec, ctx, norm_res, cumulative_retained)? {
        Some(rebuilt) => Ok((rebuilt, true)),
        None => Ok((chunk, false)),
    }
}

/// Normalizes a [`VortexScanBatch`] via [`normalize_scalar_vortex_chunk`]
/// against a dedicated per-batch [`FusedReservation`] (strictly additive with
/// `scan_ctx.reservation` in `pool`), returning `(batch, norm_res)` so
/// [`scan_morsel`] drops `norm_res` only after `batch` is consumed and dropped.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] or
/// [`DataFusionError::External`] if normalization fails.
fn normalize_scalar_vortex_batch(
    batch: VortexScanBatch,
    spec: &FusedScalarSpec,
    ctx: &mut ExecutionCtx,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
) -> DataFusionResult<(VortexScanBatch, FusedReservation)> {
    let mut norm_res = FusedReservation::new("FusedScalarAggregateExec[norm]", pool);
    if spec.needed_scan_cols.is_empty() {
        return Ok((batch, norm_res));
    }
    let VortexScanBatch::Vortex(chunk) = batch else {
        return Ok((batch, norm_res));
    };
    let mut cumulative_retained = 0_usize;
    let (norm_chunk, _) =
        normalize_scalar_vortex_chunk(chunk, spec, ctx, &mut norm_res, &mut cumulative_retained)?;
    Ok((VortexScanBatch::Vortex(norm_chunk), norm_res))
}

/// Scans one [`Morsel`] through the worker's retained `cursor` into the
/// caller's worker-local accumulator and scratch, retaining worker
/// high-water memory headroom across batches. A window continuing the
/// cursor's previous one advances its reader in place; the cursor checks
/// `cancel` before installing the window and around every batch poll.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when cancellation fires, or
/// propagates scan, decode, or [`DataFusionError::ResourcesExhausted`] errors.
async fn scan_morsel(
    morsel: Morsel,
    (cursor, cancel): (&mut WorkerScanCursor<'_>, &CancellationToken),
    spec: &FusedScalarSpec,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    scan_ctx: &mut ScalarScanBatchCtx<'_>,
    substrate: &ScalarSubstrateMetrics,
) -> DataFusionResult<usize> {
    substrate.bytes_read.add(file_scanned_bytes(&morsel.file));
    cursor.advance(morsel, cancel).await?;
    let mut segments_scanned = 0usize;
    let mut input_rows = 0usize;
    while let Some(item) = cursor.next_batch(cancel).await? {
        let (batch, norm_res) = normalize_scalar_vortex_batch(item, spec, scan_ctx.ctx, pool)?;
        let batch_rows = match &batch {
            VortexScanBatch::Vortex(arr) => arr.len(),
            VortexScanBatch::Arrow(rb) => rb.num_rows(),
        };
        segments_scanned = segments_scanned.saturating_add(1);
        input_rows = input_rows.saturating_add(batch_rows);
        consume_scan_batch(batch, spec, scan_ctx)?;
        drop(norm_res);
        // `batch` and `norm_res` have been dropped; update high-water for live
        // scratch + accumulator bytes.
        let live_bytes = scan_ctx
            .scratch
            .reserved_bytes()
            .saturating_add(scan_ctx.acc.allocated_bytes());
        reserve_high_water(scan_ctx.reservation, live_bytes)?;
    }
    substrate.segments_scanned.add(segments_scanned);
    substrate.input_rows.add(input_rows);

    Ok(segments_scanned)
}

/// Runs one independently spawned adaptive-claim scalar aggregate worker.
///
/// Pre-admits worker-local scratch and accumulator bytes against a query-owned
/// [`FusedReservation`] before allocating, drains `first_claim` followed by
/// atomic-CAS claims (or split tails of busy peer claims) from
/// `shared.scheduler`, retains high-water headroom across all morsels, and
/// releases scratch headroom once on teardown before handing the local
/// accumulator and its retained reservation back to the coordinator.
/// Cancellation is checked before each narrowed file, claim, and morsel is
/// taken, so a cancelled worker leaves unstarted work with the scheduler.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when cancellation fires,
/// [`DataFusionError::ResourcesExhausted`] if memory admission fails, or any
/// underlying object-store / Vortex decoding error.
async fn run_scalar_worker(
    worker_idx: usize,
    mut first_claim: Option<RunningClaim>,
    shared: Arc<ScalarWorkerShared>,
) -> DataFusionResult<(ScalarAggAccumulator, FusedReservation)> {
    #[cfg(test)]
    let _worker_guard = shared
        .scheduler
        .as_deref()
        .and_then(MorselScheduler::enter_worker);
    if shared.cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let mut reservation = FusedReservation::new(
        format!("FusedScalarAggregateExec[worker:{worker_idx}]"),
        &shared.pool,
    );
    let initial_acc_bytes = shared
        .spec
        .aggs
        .len()
        .saturating_mul(size_of::<ScalarAggState>());
    reservation.sync_exact(MIN_SCRATCH_RESERVATION_BYTES.saturating_add(initial_acc_bytes))?;

    let mut acc = ScalarAggAccumulator::new(&shared.spec.aggs);
    // Keep tile scratch lazy so uncompressed host-resident Primitive spans take
    // the zero-copy borrowed-slice path without ever allocating or reserving
    // `PrimitiveTileScratch<T>`; compressed spans pre-admit and allocate their
    // scratch slot on demand in `scan.rs`.
    let mut scratch = TypedTileScratch::default();
    reserve_high_water(
        &mut reservation,
        scratch
            .reserved_bytes()
            .saturating_add(acc.allocated_bytes()),
    )?;

    let vx_session = shared.spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();
    let mut scan_ctx = ScalarScanBatchCtx {
        acc: &mut acc,
        scratch: &mut scratch,
        reservation: &mut reservation,
        ctx: &mut ctx,
        cancel: Some(&shared.cancel),
        work_diag: shared.work_diag.as_ref(),
    };

    let mut cursor = WorkerScanCursor::new(
        &shared.spec.vortex_source,
        Arc::clone(&shared.object_store),
        &shared.spec.file_scan_config,
    );
    // 1. Drain pre-narrowed mixed-zone files once per file (one file open +
    //    one Vortex Scan covering all mixed zones of that file).
    while let Some((group_idx, file)) = {
        cursor.check_cancel(&shared.cancel)?;
        shared.pop_narrowed_file()
    } {
        let _ = scan_morsel(
            Morsel::new(group_idx, file, 0),
            (&mut cursor, &shared.cancel),
            &shared.spec,
            &shared.pool,
            &mut scan_ctx,
            &shared.substrate,
        )
        .await?;
    }

    // Projected scans expose unopened granules until the worker advances.
    // A count-only window has no column decoding and runs as one source step.
    while let Some(claim) = {
        cursor.check_cancel(&shared.cancel)?;
        first_claim.take().or_else(|| {
            let scheduler = shared.scheduler.as_ref()?;
            MorselScheduler::claim_for_worker(scheduler, worker_idx)
        })
    } {
        while let Some(morsel) = {
            cursor.check_cancel(&shared.cancel)?;
            if shared.spec.needed_scan_cols.is_empty() {
                claim.take_coalesced_morsel()
            } else {
                claim.next_morsel()
            }
        } {
            let morsel_units = morsel.units;
            let segs = scan_morsel(
                morsel,
                (&mut cursor, &shared.cancel),
                &shared.spec,
                &shared.pool,
                &mut scan_ctx,
                &shared.substrate,
            )
            .await?;
            if segs == 0 {
                claim.record_skipped(morsel_units);
            }
        }
    }
    cursor.release();
    let (files_opened, scans_built) = cursor.stats().plan_metrics();
    shared.substrate.files_opened.add(files_opened);
    shared.substrate.scans_built.add(scans_built);

    drop(scratch);
    reservation.sync_exact(acc.allocated_bytes())?;
    Ok((acc, reservation))
}

/// Signals `exec_cancel` immediately so sibling workers exit synchronous CPU
/// loops promptly, then aborts all remaining tasks in `join_set` and awaits
/// their exit so every worker-owned [`FusedReservation`] settles to zero
/// before the coordinator returns an error or cancellation.
async fn abort_and_drain<T: 'static>(
    exec_cancel: &CancellationToken,
    join_set: &mut tokio::task::JoinSet<T>,
) {
    exec_cancel.cancel();
    abort_and_drain_join_set(join_set).await;
}

include!("aggregate_exec/statistics.rs");

/// Reads an exact `i128` column sum from footer `col_stats`, preferring
/// `SumI128` and falling back to exact `Stat::Sum`.
fn exact_file_sum_i128(
    col_stats: &vortex::layout::layouts::file_stats::AggregateStats,
    sum_i128_fn: &vortex::array::aggregate_fn::AggregateFnRef,
) -> Option<i128> {
    match col_stats.get(sum_i128_fn) {
        VortexPrecision::Exact(s) => scalar_to_i128(&s),
        VortexPrecision::Inexact(_) | VortexPrecision::Absent => None,
    }
    .or_else(|| exact_file_stat(col_stats, Stat::Sum).and_then(|s| scalar_to_i128(&s)))
}

/// Evaluates one numeric `MIN` (`is_min == true`) or `MAX` (`is_min == false`)
/// state from exact footer `col_stats`, declining floats when `NaNCount != 0`.
fn eval_numeric_extremum_file_stat(
    col_stats: &vortex::layout::layouts::file_stats::AggregateStats,
    data_type: &DataType,
    is_min: bool,
) -> Option<ScalarAggState> {
    if matches!(data_type, DataType::Float32 | DataType::Float64) {
        let nan_cnt = scalar_to_u64(&exact_file_stat(col_stats, Stat::NaNCount)?)?;
        if nan_cnt != 0 {
            return None;
        }
    }
    let stat = exact_file_stat(col_stats, if is_min { Stat::Min } else { Stat::Max })?;
    match (data_type, is_min) {
        (DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64, true) => {
            Some(ScalarAggState::MinU64 {
                value: scalar_to_u64(&stat)?,
                has_value: true,
            })
        }
        (DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64, false) => {
            Some(ScalarAggState::MaxU64 {
                value: scalar_to_u64(&stat)?,
                has_value: true,
            })
        }
        (DataType::Float32 | DataType::Float64, true) => Some(ScalarAggState::MinF64 {
            value: scalar_to_f64(&stat)?,
            has_value: true,
        }),
        (DataType::Float32 | DataType::Float64, false) => Some(ScalarAggState::MaxF64 {
            value: scalar_to_f64(&stat)?,
            has_value: true,
        }),
        (_, true) => Some(ScalarAggState::MinI64 {
            value: i64::try_from(scalar_to_i128(&stat)?).ok()?,
            has_value: true,
        }),
        (_, false) => Some(ScalarAggState::MaxI64 {
            value: i64::try_from(scalar_to_i128(&stat)?).ok()?,
            has_value: true,
        }),
    }
}

/// Applies one variable-width byte `MIN` or `MAX` footer statistic into `acc`,
/// pre-admitting the cloned byte length on `file_res` before allocating.
fn apply_bytes_extremum_file_stat(
    col_stats: &vortex::layout::layouts::file_stats::AggregateStats,
    is_min: bool,
    acc: &mut ScalarAggAccumulator,
    agg_idx: usize,
    file_res: &mut FusedReservation,
) -> Option<()> {
    let stat = exact_file_stat(col_stats, if is_min { Stat::Min } else { Stat::Max })?;
    let len = scalar_bytes_len(&stat)?;
    file_res
        .sync_exact(acc.allocated_bytes().saturating_add(len))
        .ok()?;
    let bytes = scalar_to_bytes(&stat)?;
    acc.states_mut()[agg_idx] = if is_min {
        ScalarAggState::MinBytes(Some(bytes))
    } else {
        ScalarAggState::MaxBytes(Some(bytes))
    };
    file_res.sync_exact(acc.allocated_bytes()).ok()?;
    Some(())
}

/// Applies one non-`COUNT(*)` aggregate from exact footer `col_stats` into
/// `acc[agg_idx]`.
fn apply_file_stat_agg(
    kind: &ScalarAggKind,
    col_stats: &vortex::layout::layouts::file_stats::AggregateStats,
    non_null: u64,
    sum_i128_fn: &vortex::array::aggregate_fn::AggregateFnRef,
    acc: &mut ScalarAggAccumulator,
    agg_idx: usize,
    file_res: &mut FusedReservation,
) -> Option<()> {
    match kind {
        ScalarAggKind::CountStar => unreachable!(),
        ScalarAggKind::Count { .. } => {
            acc.states_mut()[agg_idx] = ScalarAggState::Count(i64::try_from(non_null).ok()?);
        }
        ScalarAggKind::Sum { output_type, .. } if non_null > 0 => {
            let exact_sum_i128 = exact_file_sum_i128(col_stats, sum_i128_fn)?;
            acc.states_mut()[agg_idx] = match output_type {
                DataType::Int64 => ScalarAggState::SumI64 {
                    sum: i64::try_from(exact_sum_i128).ok()?,
                    has_value: true,
                },
                DataType::UInt64 => ScalarAggState::SumU64 {
                    sum: u64::try_from(exact_sum_i128).ok()?,
                    has_value: true,
                },
                _ => return None,
            };
        }
        ScalarAggKind::Avg { .. } if non_null > 0 => {
            let exact_sum_i128 = exact_file_sum_i128(col_stats, sum_i128_fn)?;
            #[expect(
                clippy::cast_precision_loss,
                reason = "AVG accumulator stores SQL sum as f64 matching DataFusion"
            )]
            let sum_f64 = exact_sum_i128 as f64;
            acc.states_mut()[agg_idx] = ScalarAggState::Avg {
                sum: sum_f64,
                count: non_null,
            };
        }
        ScalarAggKind::Min { data_type, .. } if non_null > 0 => {
            acc.states_mut()[agg_idx] =
                eval_numeric_extremum_file_stat(col_stats, data_type, true)?;
        }
        ScalarAggKind::Max { data_type, .. } if non_null > 0 => {
            acc.states_mut()[agg_idx] =
                eval_numeric_extremum_file_stat(col_stats, data_type, false)?;
        }
        ScalarAggKind::MinBytes { .. } if non_null > 0 => {
            apply_bytes_extremum_file_stat(col_stats, true, acc, agg_idx, file_res)?;
        }
        ScalarAggKind::MaxBytes { .. } if non_null > 0 => {
            apply_bytes_extremum_file_stat(col_stats, false, acc, agg_idx, file_res)?;
        }
        ScalarAggKind::Sum { .. }
        | ScalarAggKind::Avg { .. }
        | ScalarAggKind::Min { .. }
        | ScalarAggKind::Max { .. }
        | ScalarAggKind::MinBytes { .. }
        | ScalarAggKind::MaxBytes { .. } => {}
    }
    Some(())
}

/// Logs a file-stats fast-path decline reason and returns `None`.
fn decline_file_stats(reason: &'static str, col: Option<&str>) -> Option<ScalarAggAccumulator> {
    tracing::debug!(
        reason,
        col = col.unwrap_or(""),
        "FusedScalarAggregateExec file-stats fast path declined"
    );
    None
}

/// Attempts to answer all unfiltered aggregates in `spec.aggs` for one opened
/// Vortex file purely from its footer `file_stats()` (zero segment I/O).
///
/// Pre-admits accumulator bytes on `file_res` BEFORE allocating
/// [`ScalarAggAccumulator`]; returns `None` on missing/inexact stats or memory
/// pool exhaustion so the caller falls back cleanly.
fn try_answer_unfiltered_from_file_stats(
    opened: &vortex::file::VortexFile,
    spec: &FusedScalarSpec,
    col_names: &[String],
    file_res: &mut FusedReservation,
) -> Option<ScalarAggAccumulator> {
    let row_count = opened.row_count();
    let initial_acc_bytes = spec.aggs.len().saturating_mul(size_of::<ScalarAggState>());
    file_res.sync_exact(initial_acc_bytes).ok()?;
    let mut acc = ScalarAggAccumulator::new(&spec.aggs);
    if row_count == 0 {
        return Some(acc);
    }
    let Some(file_stats) = opened.file_stats() else {
        return decline_file_stats("missing_file_stats", None);
    };
    let Some(struct_fields) = opened.footer().dtype().as_struct_fields_opt() else {
        return decline_file_stats("non_struct_dtype", None);
    };
    let sum_i128_fn = SumI128.bind(EmptyOptions);

    for (agg_idx, kind) in spec.aggs.iter().enumerate() {
        if matches!(kind, ScalarAggKind::CountStar) {
            let n = i64::try_from(row_count).ok()?;
            acc.states_mut()[agg_idx] = ScalarAggState::Count(n);
            continue;
        }
        let col_name = col_names.get(kind.col_idx()?)?;
        let Some(col_dtype) = struct_fields.field(col_name) else {
            return decline_file_stats("missing_col_dtype", Some(col_name));
        };
        let Some((col_stats, _)) = file_stats.get_by_path(&FieldPath::from_name(col_name.as_str()))
        else {
            return decline_file_stats("missing_col_stats", Some(col_name));
        };
        let null_count: u64 = if col_dtype.is_nullable() {
            let Some(nc) =
                exact_file_stat(col_stats, Stat::NullCount).and_then(|s| scalar_to_u64(&s))
            else {
                return decline_file_stats("inexact_null_count", Some(col_name));
            };
            nc
        } else {
            0
        };
        let non_null = row_count.checked_sub(null_count)?;
        if apply_file_stat_agg(
            kind,
            col_stats,
            non_null,
            &sum_i128_fn,
            &mut acc,
            agg_idx,
            file_res,
        )
        .is_none()
        {
            return decline_file_stats("inexact_agg_stat", Some(col_name));
        }
    }
    Some(acc)
}

include!("aggregate_exec/zone_walk.rs");

/// Computes the [`ZonedColReqs`] needed to answer `agg_indices` for one column.
fn zoned_col_reqs(spec: &FusedScalarSpec, agg_indices: &[usize]) -> Option<ZonedColReqs> {
    let mut need_sum = false;
    let mut need_min = false;
    let mut need_max = false;
    let data_type = spec.aggs[agg_indices[0]].input_type().cloned()?;
    for &agg_idx in agg_indices {
        match &spec.aggs[agg_idx] {
            ScalarAggKind::Sum { .. } | ScalarAggKind::Avg { .. } => need_sum = true,
            ScalarAggKind::Min { .. } | ScalarAggKind::MinBytes { .. } => need_min = true,
            ScalarAggKind::Max { .. } | ScalarAggKind::MaxBytes { .. } => need_max = true,
            ScalarAggKind::Count { .. } | ScalarAggKind::CountStar => {}
        }
    }
    Some(ZonedColReqs {
        need_sum,
        need_min,
        need_max,
        data_type,
    })
}

/// Converts a zoned numeric extremum (`MIN` when `is_min`, `MAX` otherwise)
/// from `summary` into a [`ScalarAggState`].
fn zoned_numeric_extremum_state(
    summary: &ZonedColSummary,
    data_type: &DataType,
    is_min: bool,
) -> Option<ScalarAggState> {
    match (data_type, is_min) {
        (DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64, true) => {
            Some(ScalarAggState::MinU64 {
                value: summary.min_u64?,
                has_value: true,
            })
        }
        (DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64, false) => {
            Some(ScalarAggState::MaxU64 {
                value: summary.max_u64?,
                has_value: true,
            })
        }
        (DataType::Float32 | DataType::Float64, true) => Some(ScalarAggState::MinF64 {
            value: summary.min_f64?,
            has_value: true,
        }),
        (DataType::Float32 | DataType::Float64, false) => Some(ScalarAggState::MaxF64 {
            value: summary.max_f64?,
            has_value: true,
        }),
        (_, true) => Some(ScalarAggState::MinI64 {
            value: summary.min_i64?,
            has_value: true,
        }),
        (_, false) => Some(ScalarAggState::MaxI64 {
            value: summary.max_i64?,
            has_value: true,
        }),
    }
}

/// Applies all column aggregates in `agg_indices` from `summary` into `acc`,
/// pre-admitting cloned byte extremum lengths against `file_res`.
fn apply_zoned_summary_to_aggs(
    spec: &FusedScalarSpec,
    agg_indices: &[usize],
    summary: &ZonedColSummary,
    acc: &mut ScalarAggAccumulator,
    file_res: &mut FusedReservation,
) -> Option<()> {
    for &agg_idx in agg_indices {
        match &spec.aggs[agg_idx] {
            ScalarAggKind::Count { .. } => {
                acc.states_mut()[agg_idx] =
                    ScalarAggState::Count(i64::try_from(summary.non_null_count).ok()?);
            }
            ScalarAggKind::Sum { output_type, .. } if summary.has_non_null => {
                acc.states_mut()[agg_idx] = match output_type {
                    DataType::Int64 => ScalarAggState::SumI64 {
                        sum: i64::try_from(summary.sum_i128).ok()?,
                        has_value: true,
                    },
                    DataType::UInt64 => ScalarAggState::SumU64 {
                        sum: u64::try_from(summary.sum_i128).ok()?,
                        has_value: true,
                    },
                    _ => return None,
                };
            }
            ScalarAggKind::Avg { .. } if summary.has_non_null => {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "AVG accumulator stores SQL sum as f64 matching DataFusion"
                )]
                let sum_f64 = summary.sum_i128 as f64;
                acc.states_mut()[agg_idx] = ScalarAggState::Avg {
                    sum: sum_f64,
                    count: summary.non_null_count,
                };
            }
            ScalarAggKind::Min { data_type, .. } if summary.has_non_null => {
                acc.states_mut()[agg_idx] = zoned_numeric_extremum_state(summary, data_type, true)?;
            }
            ScalarAggKind::Max { data_type, .. } if summary.has_non_null => {
                acc.states_mut()[agg_idx] =
                    zoned_numeric_extremum_state(summary, data_type, false)?;
            }
            ScalarAggKind::MinBytes { .. } if summary.has_non_null => {
                let bytes = summary.min_bytes.as_ref()?;
                file_res
                    .sync_exact(file_res.reserved().saturating_add(bytes.len()))
                    .ok()?;
                acc.states_mut()[agg_idx] = ScalarAggState::MinBytes(Some(bytes.clone()));
            }
            ScalarAggKind::MaxBytes { .. } if summary.has_non_null => {
                let bytes = summary.max_bytes.as_ref()?;
                file_res
                    .sync_exact(file_res.reserved().saturating_add(bytes.len()))
                    .ok()?;
                acc.states_mut()[agg_idx] = ScalarAggState::MaxBytes(Some(bytes.clone()));
            }
            ScalarAggKind::CountStar
            | ScalarAggKind::Sum { .. }
            | ScalarAggKind::Avg { .. }
            | ScalarAggKind::Min { .. }
            | ScalarAggKind::Max { .. }
            | ScalarAggKind::MinBytes { .. }
            | ScalarAggKind::MaxBytes { .. } => {}
        }
    }
    Some(())
}

/// Attempts to answer all unfiltered aggregates in `spec.aggs` for one opened
/// Vortex file by walking each needed column's `Zoned` layout spans.
///
/// Pre-admits accumulator and stats decode bytes on `file_res` BEFORE
/// allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
async fn try_answer_unfiltered_from_zoned(
    opened: &vortex::file::VortexFile,
    session: &VortexSession,
    spec: &FusedScalarSpec,
    col_names: &[String],
    file_res: &mut FusedReservation,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<ScalarAggAccumulator>> {
    let row_count = opened.row_count();
    let initial_acc_bytes = spec.aggs.len().saturating_mul(size_of::<ScalarAggState>());
    if file_res.sync_exact(initial_acc_bytes).is_err() {
        return Ok(None);
    }
    let mut acc = ScalarAggAccumulator::new(&spec.aggs);
    if row_count == 0 {
        return Ok(Some(acc));
    }
    let Some(struct_fields) = opened.footer().dtype().as_struct_fields_opt() else {
        return Ok(None);
    };

    for (agg_idx, kind) in spec.aggs.iter().enumerate() {
        if matches!(kind, ScalarAggKind::CountStar) {
            let Ok(n) = i64::try_from(row_count) else {
                return Ok(None);
            };
            acc.states_mut()[agg_idx] = ScalarAggState::Count(n);
        }
    }

    for (col_slot, col_name) in col_names.iter().enumerate() {
        let agg_indices = &spec.col_to_aggs[col_slot];
        if agg_indices.is_empty() {
            continue;
        }
        let Some(field_idx) = struct_fields.find(col_name) else {
            return Ok(None);
        };
        let Ok(Some(col_layout)) = opened.footer().layout().slot(field_idx + 1) else {
            return Ok(None);
        };
        if col_layout.row_count() != row_count {
            return Ok(None);
        }
        let Some(reqs) = zoned_col_reqs(spec, agg_indices) else {
            return Ok(None);
        };
        let mut summary = ZonedColSummary::default();
        if !walk_unfiltered_col_zoned(
            &col_layout,
            opened,
            session,
            &reqs,
            &mut summary,
            file_res,
            cancel,
        )
        .await?
        {
            return Ok(None);
        }
        if apply_zoned_summary_to_aggs(spec, agg_indices, &summary, &mut acc, file_res).is_none() {
            return Ok(None);
        }
    }

    Ok(Some(acc))
}

include!("aggregate_exec/zone_filter.rs");

/// Stateful runner for the exact `Zoned` / file-stats summary fast path over
/// coalesced Vortex files in one scalar aggregate execution.
struct ZonedScalarSummarizer<'a> {
    /// Classified zoned summary plan (unfiltered or `col != 0` count).
    plan: &'a ZonedScalarPlan,
    /// Immutable scalar aggregate specification.
    spec: &'a FusedScalarSpec,
    /// Shared Vortex session for opening files and reading zone stats.
    session: VortexSession,
    /// Object store backing the Vortex files.
    object_store: &'a Arc<dyn ObjectStore>,
    /// Query memory pool for pre-admitting per-file and summary reservations.
    pool: &'a Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// Execution-local cooperative cancellation token.
    cancel: &'a CancellationToken,
}

impl ZonedScalarSummarizer<'_> {
    /// Evaluates one coalesced [`PartitionedFile`] under `self.plan`,
    /// pre-admitting all stats decoding, mixed-range growth, and per-file
    /// accumulator state on `self.pool` BEFORE allocating, and returning exact
    /// stats contribution, narrowed mixed-zone fallback, or full-file fallback.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `self.cancel` fires or opening
    /// the Vortex file fails.
    async fn summarize_file(
        &self,
        group_idx: usize,
        file: PartitionedFile,
    ) -> DataFusionResult<FileZonedOutcome> {
        if self.cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        if file.range.is_some() || file.extensions.get::<VortexAccessPlan>().is_some() {
            tracing::debug!(
                path = %file.object_meta.location,
                has_range = file.range.is_some(),
                has_access_plan = file.extensions.get::<VortexAccessPlan>().is_some(),
                "FusedScalarAggregateExec zoned summary declined: partial file range or access plan"
            );
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        }

        if let ZonedScalarPlan::CountEqBytes { col_name, literal } = self.plan {
            return Ok(self.try_prune_count_eq_bytes_cached(col_name, literal, group_idx, file));
        }

        let open_fut =
            crate::vortex_scan::open_session_vortex_file(&self.session, self.object_store, &file);
        let opened = tokio::select! {
            biased;
            () = self.cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = open_fut => match res {
                Ok(f) => f,
                Err(err) => {
                    self.cancel.cancel();
                    return Err(err);
                }
            },
        };
        // The walks below read the zones of the aggregates' own columns, and
        // only when file statistics did not already answer.
        let opened = crate::vortex_scan::acquire_session_metadata(
            &self.session,
            self.object_store,
            &file,
            opened,
        );

        let mut file_res = FusedReservation::new("FusedScalarAggregateExec[zoned_file]", self.pool);
        let initial_acc_bytes = self
            .spec
            .aggs
            .len()
            .saturating_mul(size_of::<ScalarAggState>());
        if opened.row_count() == 0 {
            if file_res.sync_exact(initial_acc_bytes).is_err() {
                return Ok(FileZonedOutcome::Fallback(group_idx, file));
            }
            return Ok(FileZonedOutcome::Exact(
                ScalarAggAccumulator::new(&self.spec.aggs),
                file_res,
            ));
        }

        match self.plan {
            ZonedScalarPlan::Unfiltered { col_names } => {
                self.summarize_unfiltered(&opened, col_names, group_idx, file, file_res)
                    .await
            }
            ZonedScalarPlan::CountNotEqZero { col_name } => {
                self.summarize_count_not_eq_zero(
                    &opened,
                    col_name,
                    group_idx,
                    file,
                    file_res,
                    initial_acc_bytes,
                )
                .await
            }
            ZonedScalarPlan::CountEqBytes { .. } => Ok(FileZonedOutcome::Fallback(group_idx, file)),
        }
    }

    /// Prunes a cached file for `SELECT COUNT(*) ... WHERE col = literal`
    /// purely from its resident [`crate::storage::file_cache::PreparedFileIndex`]
    /// resolved by top-level physical field name without issuing any
    /// object-store read or opening a Vortex scan stream.
    fn try_prune_count_eq_bytes_cached(
        &self,
        col_name: &str,
        literal: &[u8],
        group_idx: usize,
        file: PartitionedFile,
    ) -> FileZonedOutcome {
        use crate::storage::file_cache::StatScalar;

        let Some(cached) = crate::vortex_scan::lookup_cached_opened_vortex_file(
            &self.session,
            self.object_store,
            &file,
        ) else {
            return FileZonedOutcome::Fallback(group_idx, file);
        };
        let Some(phys_col_idx) = cached
            .file()
            .footer()
            .dtype()
            .as_struct_fields_opt()
            .and_then(|st| st.find(col_name))
        else {
            return FileZonedOutcome::Fallback(group_idx, file);
        };
        let Some(prepared) = cached.prepared_index() else {
            return FileZonedOutcome::Fallback(group_idx, file);
        };
        let idx = prepared.value();
        let Some(col) = idx.columns.get(phys_col_idx) else {
            return FileZonedOutcome::Fallback(group_idx, file);
        };
        let stats = &col.file_stats;
        let all_null = idx.row_count == 0
            || stats
                .null_count
                .is_some_and(|nc| u64::from(nc) >= idx.row_count);
        let below_min = stats.exact
            && matches!(&stats.min, Some(StatScalar::Bytes(b)) if literal < b.as_slice());
        let above_max = stats.exact
            && matches!(&stats.max, Some(StatScalar::Bytes(b)) if literal > b.as_slice());
        if !(all_null || below_min || above_max) {
            return FileZonedOutcome::Fallback(group_idx, file);
        }
        let mut file_res = FusedReservation::new("FusedScalarAggregateExec[zoned_file]", self.pool);
        let initial_acc_bytes = self
            .spec
            .aggs
            .len()
            .saturating_mul(size_of::<ScalarAggState>());
        if file_res.sync_exact(initial_acc_bytes).is_err() {
            return FileZonedOutcome::Fallback(group_idx, file);
        }
        FileZonedOutcome::Exact(ScalarAggAccumulator::new(&self.spec.aggs), file_res)
    }

    /// Evaluates one non-empty file under [`ZonedScalarPlan::Unfiltered`],
    /// preferring footer file stats before walking `Zoned` layout spans.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `self.cancel` fires.
    async fn summarize_unfiltered(
        &self,
        opened: &vortex::file::VortexFile,
        col_names: &[String],
        group_idx: usize,
        file: PartitionedFile,
        mut file_res: FusedReservation,
    ) -> DataFusionResult<FileZonedOutcome> {
        if let Some(acc) =
            try_answer_unfiltered_from_file_stats(opened, self.spec, col_names, &mut file_res)
        {
            if file_res.sync_exact(acc.allocated_bytes()).is_ok() {
                return Ok(FileZonedOutcome::Exact(acc, file_res));
            }
            drop(acc);
            drop(file_res);
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        }
        let _ = file_res.sync_exact(0);
        if let Some(acc) = try_answer_unfiltered_from_zoned(
            opened,
            &self.session,
            self.spec,
            col_names,
            &mut file_res,
            self.cancel,
        )
        .await?
        {
            if file_res.sync_exact(acc.allocated_bytes()).is_ok() {
                return Ok(FileZonedOutcome::Exact(acc, file_res));
            }
            drop(acc);
            drop(file_res);
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        }
        drop(file_res);
        Ok(FileZonedOutcome::Fallback(group_idx, file))
    }

    /// Attempts to answer `COUNT` under `col != 0` purely from footer file
    /// statistics (all-null, all-zero, or strictly non-zero).
    fn try_count_not_eq_zero_file_stats(
        &self,
        opened: &vortex::file::VortexFile,
        col_name: &str,
        row_count: u64,
        initial_acc_bytes: usize,
        file_res: &mut FusedReservation,
    ) -> Option<ScalarAggAccumulator> {
        let file_stats = opened.file_stats()?;
        let struct_fields = opened.footer().dtype().as_struct_fields_opt()?;
        let col_dtype = struct_fields.field(col_name)?;
        let (col_stats, _) = file_stats.get_by_path(&FieldPath::from_name(col_name))?;
        let nc = if col_dtype.is_nullable() {
            exact_file_stat(col_stats, Stat::NullCount).and_then(|s| scalar_to_u64(&s))
        } else {
            Some(0_u64)
        };
        if nc == Some(row_count) {
            file_res.sync_exact(initial_acc_bytes).ok()?;
            return Some(ScalarAggAccumulator::new(&self.spec.aggs));
        }
        let min_v = exact_file_stat(col_stats, Stat::Min).and_then(|s| scalar_to_i128(&s));
        let max_v = exact_file_stat(col_stats, Stat::Max).and_then(|s| scalar_to_i128(&s));
        if min_v == Some(0) && max_v == Some(0) {
            file_res.sync_exact(initial_acc_bytes).ok()?;
            return Some(ScalarAggAccumulator::new(&self.spec.aggs));
        }
        if (min_v.is_some_and(|m| m > 0) || max_v.is_some_and(|m| m < 0))
            && let Some(nulls) = nc
            && let Some(non_null) = row_count.checked_sub(nulls)
            && let Ok(cnt) = i64::try_from(non_null)
        {
            file_res.sync_exact(initial_acc_bytes).ok()?;
            let mut acc = ScalarAggAccumulator::new(&self.spec.aggs);
            for s in acc.states_mut() {
                *s = ScalarAggState::Count(cnt);
            }
            return Some(acc);
        }
        None
    }

    /// Evaluates one non-empty file under [`ZonedScalarPlan::CountNotEqZero`],
    /// checking footer stats before walking `Zoned` layout spans to isolate
    /// mixed zones.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `self.cancel` fires.
    async fn summarize_count_not_eq_zero(
        &self,
        opened: &vortex::file::VortexFile,
        col_name: &str,
        group_idx: usize,
        file: PartitionedFile,
        mut file_res: FusedReservation,
        initial_acc_bytes: usize,
    ) -> DataFusionResult<FileZonedOutcome> {
        let row_count = opened.row_count();
        if let Some(acc) = self.try_count_not_eq_zero_file_stats(
            opened,
            col_name,
            row_count,
            initial_acc_bytes,
            &mut file_res,
        ) {
            return Ok(FileZonedOutcome::Exact(acc, file_res));
        }

        let Some(struct_fields) = opened.footer().dtype().as_struct_fields_opt() else {
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        };
        let Some(field_idx) = struct_fields.find(col_name) else {
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        };
        let Ok(Some(col_layout)) = opened.footer().layout().slot(field_idx + 1) else {
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        };
        if col_layout.row_count() != row_count {
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        }
        let mut exact_count = 0_u64;
        let mut mixed_ranges: Vec<Range<u64>> = Vec::new();
        if !walk_not_eq_zero_zoned(
            &col_layout,
            opened,
            &self.session,
            &mut exact_count,
            &mut mixed_ranges,
            &mut file_res,
            self.cancel,
        )
        .await?
        {
            drop(mixed_ranges);
            drop(file_res);
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        }
        let Ok(cnt) = i64::try_from(exact_count) else {
            drop(mixed_ranges);
            drop(file_res);
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        };
        let mixed_ranges_bytes = mixed_ranges
            .capacity()
            .saturating_mul(size_of::<Range<u64>>());
        if file_res
            .sync_exact(mixed_ranges_bytes.saturating_add(initial_acc_bytes))
            .is_err()
        {
            drop(mixed_ranges);
            drop(file_res);
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        }
        let mut acc = ScalarAggAccumulator::new(&self.spec.aggs);
        for s in acc.states_mut() {
            *s = ScalarAggState::Count(cnt);
        }
        if mixed_ranges.is_empty() {
            drop(mixed_ranges);
            let _ = file_res.sync_exact(acc.allocated_bytes());
            return Ok(FileZonedOutcome::Exact(acc, file_res));
        }
        let mut narrowed_file = file;
        narrowed_file
            .extensions
            .insert(VortexAccessPlan::default().with_row_ranges(mixed_ranges));
        Ok(FileZonedOutcome::Partial {
            acc,
            file_res,
            mixed_ranges_bytes,
            group_idx,
            narrowed_file,
        })
    }
}

include!("aggregate_exec/scan.rs");

#[cfg(test)]
mod tests;
