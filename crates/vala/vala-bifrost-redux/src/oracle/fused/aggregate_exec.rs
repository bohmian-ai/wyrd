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
use vortex::encodings::fastlanes::{BitPacked, FoR, RLE};
use vortex::expr::stats::{Precision as VortexPrecision, Stat};
use vortex::layout::{LayoutReaderContext, LayoutRef};
use vortex::mask::Mask;
use vortex::session::VortexSession;
use vortex_datafusion::{VortexAccessPlan, VortexScanBatch, VortexSource};

use crate::oracle::profile::{
    BYTES_READ_METRIC, FILES_OPENED_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
};
use crate::oracle::vortex_engine::morsel::{
    Morsel, MorselScheduler, RunningClaim, file_scanned_bytes,
};
use crate::oracle::vortex_engine::vector::unwrap_shared;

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
pub(crate) struct FusedScalarAggregateExec {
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
        let substrate = ScalarSubstrateMetrics {
            files_opened: MetricBuilder::new(&self.metrics).counter(FILES_OPENED_METRIC, partition),
            scans_built: MetricBuilder::new(&self.metrics).counter(SCANS_BUILT_METRIC, partition),
            segments_scanned: MetricBuilder::new(&self.metrics)
                .counter(SEGMENTS_SCANNED_METRIC, partition),
            bytes_read: MetricBuilder::new(&self.metrics).counter(BYTES_READ_METRIC, partition),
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
            baseline.record_output(batch.num_rows());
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
        || cur.as_opt::<BitPacked>().is_some()
        || cur.as_opt::<FoR>().is_some()
        || cur.as_opt::<RLE>().is_some()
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
        return Ok((chunk, false));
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
    Ok((rebuilt.into_array(), true))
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

/// Scans one [`Morsel`] into the caller's worker-local accumulator and scratch,
/// checking cancellation across open and batch-stream polls while retaining
/// worker high-water memory headroom across batches.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when cancellation fires, or
/// propagates scan, decode, or [`DataFusionError::ResourcesExhausted`] errors.
async fn scan_morsel(
    morsel: Morsel,
    spec: &FusedScalarSpec,
    object_store: &Arc<dyn ObjectStore>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    scan_ctx: &mut ScalarScanBatchCtx<'_>,
) -> DataFusionResult<usize> {
    if scan_ctx.cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let open_fut = spec.vortex_source.open_scan_batches(
        Arc::clone(object_store),
        &spec.file_scan_config,
        morsel.group_idx,
        morsel.file,
    )?;

    let mut batch_stream = match scan_ctx.cancel {
        Some(token) => tokio::select! {
            biased;
            () = token.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = open_fut => res?,
        },
        None => open_fut.await?,
    };

    let mut segments_scanned = 0usize;
    loop {
        let next_item = match scan_ctx.cancel {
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
        let (batch, norm_res) = normalize_scalar_vortex_batch(item?, spec, scan_ctx.ctx, pool)?;
        segments_scanned = segments_scanned.saturating_add(1);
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
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when cancellation fires,
/// [`DataFusionError::ResourcesExhausted`] if memory admission fails, or any
/// underlying object-store / Vortex decoding error.
async fn run_scalar_worker(
    worker_idx: usize,
    first_claim: Option<RunningClaim>,
    shared: Arc<ScalarWorkerShared>,
) -> DataFusionResult<(ScalarAggAccumulator, FusedReservation)> {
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

    let mut w_files_opened = 0usize;
    let mut w_scans_built = 0usize;
    let mut w_segments_scanned = 0usize;
    let mut w_bytes_read = 0usize;

    // 1. Drain pre-narrowed mixed-zone files once per file (one file open +
    //    one Vortex Scan covering all mixed zones of that file).
    while let Some((group_idx, file)) = shared.pop_narrowed_file() {
        w_files_opened = w_files_opened.saturating_add(1);
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&file));
        let segs = scan_morsel(
            Morsel { group_idx, file },
            &shared.spec,
            &shared.object_store,
            &shared.pool,
            &mut scan_ctx,
        )
        .await?;
        w_segments_scanned = w_segments_scanned.saturating_add(segs);
    }

    // 2. Drain morsel-scheduled claims, coalescing all contiguous units in
    //    each claim into a single file open + Scan instead of re-opening per
    //    atomic morsel unit.
    let mut current_claim = first_claim.or_else(|| {
        shared
            .scheduler
            .as_ref()
            .and_then(|s| MorselScheduler::claim_for_worker(s, worker_idx))
    });
    while let Some(claim) = current_claim {
        if let Some(morsel) = claim.take_coalesced_morsel() {
            w_files_opened = w_files_opened.saturating_add(1);
            w_scans_built = w_scans_built.saturating_add(1);
            w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
            let segs = scan_morsel(
                morsel,
                &shared.spec,
                &shared.object_store,
                &shared.pool,
                &mut scan_ctx,
            )
            .await?;
            w_segments_scanned = w_segments_scanned.saturating_add(segs);
        }
        drop(claim);
        current_claim = shared
            .scheduler
            .as_ref()
            .and_then(|s| MorselScheduler::claim_for_worker(s, worker_idx));
    }

    shared.substrate.files_opened.add(w_files_opened);
    shared.substrate.scans_built.add(w_scans_built);
    shared.substrate.segments_scanned.add(w_segments_scanned);
    shared.substrate.bytes_read.add(w_bytes_read);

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

/// Eligible exact `Zoned` / file-stats summary strategy for a scalar aggregate.
enum ZonedScalarPlan {
    /// Unfiltered scalar aggregates (`COUNT(*)`, `COUNT(col)`, `SUM(int_col)`,
    /// `AVG(int_col)`, `MIN(col)`, `MAX(col)`) answered directly from exact
    /// Vortex file or per-zone `Zoned` statistics.
    Unfiltered {
        /// File-schema column name aligned with [`FusedScalarSpec::needed_scan_cols`].
        col_names: Vec<String>,
    },
    /// Single-column integer `SELECT COUNT(*) ... WHERE col <> 0` answered
    /// per-zone from `Zoned` `min`/`max`/`null_count`, decoding only mixed zones.
    CountNotEqZero {
        /// File-schema column name referenced by `col <> 0`.
        col_name: String,
    },
}

/// Returns `true` when `dt` is a fixed-width integer Arrow type.
#[inline]
const fn is_int_data_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
    )
}

/// Returns `true` when `dt` is a signed/unsigned integer, date, timestamp, or
/// floating-point type supported by [`ScalarAggKind::Min`] / [`ScalarAggKind::Max`].
#[inline]
const fn is_orderable_numeric_type(dt: &DataType) -> bool {
    is_int_data_type(dt)
        || matches!(
            dt,
            DataType::Date32
                | DataType::Date64
                | DataType::Timestamp(_, _)
                | DataType::Float32
                | DataType::Float64
        )
}

/// Returns `true` when `expr` is an integer literal equal to zero.
fn is_zero_int_literal(expr: &Arc<dyn PhysicalExpr>) -> bool {
    let Some(lit) = (expr.as_ref() as &dyn Any).downcast_ref::<Literal>() else {
        return false;
    };
    matches!(
        lit.value(),
        ScalarValue::Int8(Some(0))
            | ScalarValue::Int16(Some(0))
            | ScalarValue::Int32(Some(0))
            | ScalarValue::Int64(Some(0))
            | ScalarValue::UInt8(Some(0))
            | ScalarValue::UInt16(Some(0))
            | ScalarValue::UInt32(Some(0))
            | ScalarValue::UInt64(Some(0))
    )
}

/// Extracts the column name when `expr` is a direct [`Column`] or an
/// integer-to-integer [`CastExpr`] wrapping a [`Column`].
fn extract_int_col_name(expr: &Arc<dyn PhysicalExpr>) -> Option<String> {
    if let Some(col) = (expr.as_ref() as &dyn Any).downcast_ref::<Column>() {
        return Some(col.name().to_owned());
    }
    if let Some(cast) = (expr.as_ref() as &dyn Any).downcast_ref::<CastExpr>()
        && is_int_data_type(cast.cast_type())
    {
        return extract_int_col_name(cast.expr());
    }
    None
}

/// Matches a single-column integer `col <> 0` (or `0 <> col`) predicate and
/// returns the column name.
fn match_col_not_eq_zero(pred: &Arc<dyn PhysicalExpr>) -> Option<String> {
    let bin = (pred.as_ref() as &dyn Any).downcast_ref::<BinaryExpr>()?;
    if *bin.op() != Operator::NotEq {
        return None;
    }
    if is_zero_int_literal(bin.right()) {
        return extract_int_col_name(bin.left());
    }
    if is_zero_int_literal(bin.left()) {
        return extract_int_col_name(bin.right());
    }
    None
}

/// Classifies `spec` into a [`ZonedScalarPlan`] when exact file/`Zoned`
/// statistics can answer whole files or zones without decoding data rows.
fn classify_zoned_scalar_plan(spec: &FusedScalarSpec) -> Option<ZonedScalarPlan> {
    if spec.aggs.is_empty() {
        return None;
    }
    let file_schema = spec.file_scan_config.file_schema();
    if !spec.has_filter && spec.vortex_source.predicate().is_none() {
        let all_supported = spec.aggs.iter().all(|agg| match agg {
            ScalarAggKind::CountStar
            | ScalarAggKind::Count { .. }
            | ScalarAggKind::MinBytes { .. }
            | ScalarAggKind::MaxBytes { .. } => true,
            ScalarAggKind::Sum {
                input_type,
                output_type,
                ..
            } => {
                is_int_data_type(input_type)
                    && matches!(output_type, DataType::Int64 | DataType::UInt64)
            }
            ScalarAggKind::Avg { input_type, .. } => is_int_data_type(input_type),
            ScalarAggKind::Min { data_type, .. } | ScalarAggKind::Max { data_type, .. } => {
                is_orderable_numeric_type(data_type)
            }
        });
        if !all_supported {
            return None;
        }
        let proj_schema = spec.file_scan_config.projected_schema().ok()?;
        let mut col_names = Vec::with_capacity(spec.needed_scan_cols.len());
        for &raw_idx in &spec.needed_scan_cols {
            let field = proj_schema.fields().get(raw_idx)?;
            if file_schema.index_of(field.name()).is_err() {
                return None;
            }
            col_names.push(field.name().clone());
        }
        return Some(ZonedScalarPlan::Unfiltered { col_names });
    }

    if spec
        .aggs
        .iter()
        .all(|a| matches!(a, ScalarAggKind::CountStar))
        && let Some(pred) = spec.vortex_source.predicate()
        && let Some(col_name) = match_col_not_eq_zero(pred)
        && let Ok(file_idx) = file_schema.index_of(&col_name)
        && is_int_data_type(file_schema.field(file_idx).data_type())
    {
        return Some(ZonedScalarPlan::CountNotEqZero { col_name });
    }

    None
}

/// Extracts an integer value as `i128` from a non-null Vortex [`Scalar`]
/// (unwrapping temporal/extension storage scalars when present).
fn scalar_to_i128(scalar: &Scalar) -> Option<i128> {
    if scalar.is_null() {
        return None;
    }
    let unwrapped = scalar.as_extension_opt().map(|ext| ext.to_storage_scalar());
    let scalar = unwrapped.as_ref().unwrap_or(scalar);
    if let Some(dec) = scalar.as_decimal_opt() {
        return match dec.decimal_value()? {
            DecimalValue::I8(v) => Some(i128::from(v)),
            DecimalValue::I16(v) => Some(i128::from(v)),
            DecimalValue::I32(v) => Some(i128::from(v)),
            DecimalValue::I64(v) => Some(i128::from(v)),
            DecimalValue::I128(v) => Some(v),
            DecimalValue::I256(_) => None,
        };
    }
    let prim = scalar.as_primitive_opt()?;
    match prim.ptype() {
        PType::I8 => prim.as_::<i8>().map(i128::from),
        PType::I16 => prim.as_::<i16>().map(i128::from),
        PType::I32 => prim.as_::<i32>().map(i128::from),
        PType::I64 => prim.as_::<i64>().map(i128::from),
        PType::U8 => prim.as_::<u8>().map(i128::from),
        PType::U16 => prim.as_::<u16>().map(i128::from),
        PType::U32 => prim.as_::<u32>().map(i128::from),
        PType::U64 => prim.as_::<u64>().map(i128::from),
        _ => None,
    }
}

/// Extracts a `u64` count from a non-null Vortex [`Scalar`].
fn scalar_to_u64(scalar: &Scalar) -> Option<u64> {
    u64::try_from(scalar_to_i128(scalar)?).ok()
}

/// Extracts an `f64` value from a non-null floating-point Vortex [`Scalar`].
fn scalar_to_f64(scalar: &Scalar) -> Option<f64> {
    if scalar.is_null() {
        return None;
    }
    let prim = scalar.as_primitive_opt()?;
    match prim.ptype() {
        PType::F32 => prim.as_::<f32>().map(f64::from),
        PType::F64 => prim.as_::<f64>(),
        _ => None,
    }
}

/// Returns the byte length of a non-null UTF-8 or binary Vortex [`Scalar`]
/// without allocating, so callers can pre-admit before copying into `Vec<u8>`.
fn scalar_bytes_len(scalar: &Scalar) -> Option<usize> {
    if scalar.is_null() {
        return None;
    }
    if let Some(u) = scalar.as_utf8_opt().and_then(|u| u.value()) {
        return Some(u.len());
    }
    if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
        return Some(b.len());
    }
    None
}

/// Extracts UTF-8 or binary bytes from a non-null Vortex [`Scalar`].
fn scalar_to_bytes(scalar: &Scalar) -> Option<Vec<u8>> {
    if scalar.is_null() {
        return None;
    }
    if let Some(u) = scalar.as_utf8_opt().and_then(|u| u.value()) {
        return Some(u.as_bytes().to_vec());
    }
    if let Some(b) = scalar.as_binary_opt().and_then(|b| b.value()) {
        return Some(b.as_slice().to_vec());
    }
    None
}

/// Reads an exact file-level statistic for `col_stats`, returning `None` if
/// absent or inexact.
fn exact_file_stat(
    col_stats: &vortex::layout::layouts::file_stats::AggregateStats,
    stat: Stat,
) -> Option<Scalar> {
    let agg_fn = stat.aggregate_fn()?;
    match col_stats.get(&agg_fn) {
        VortexPrecision::Exact(s) => Some(s),
        VortexPrecision::Inexact(_) | VortexPrecision::Absent => None,
    }
}

/// Estimates conservative heap bytes needed for `coalesce_full_file_ranges`
/// temporary tables, coalesced output `PartitionedFile` clones, and
/// `fallback_by_group` vectors so the `Zoned` summary fast path pre-admits on
/// the query `MemoryPool` BEFORE allocating any of them.
fn estimate_zoned_summary_sched_bytes(file_groups: &[FileGroup]) -> usize {
    let mut total_files = 0_usize;
    let mut owned_bytes = 0_usize;
    for fg in file_groups {
        for f in fg.files() {
            total_files = total_files.saturating_add(1);
            owned_bytes = owned_bytes
                .saturating_add(f.object_meta.location.as_ref().len())
                .saturating_add(
                    f.partition_values
                        .len()
                        .saturating_mul(size_of::<ScalarValue>().saturating_add(32)),
                );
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
    let fallback_outer_bytes = file_groups
        .len()
        .saturating_mul(size_of::<Vec<PartitionedFile>>());
    let fallback_inner_bytes = total_files
        .saturating_mul(2)
        .saturating_mul(size_of::<PartitionedFile>());
    entries_bytes
        .saturating_add(by_path_bytes)
        .saturating_add(actions_bytes)
        .saturating_add(out_bytes)
        .saturating_add(fallback_outer_bytes)
        .saturating_add(fallback_inner_bytes)
}

/// Estimates retained heap bytes for `partial_narrowed_files`: its backing
/// `Vec` capacity plus each owned [`PartitionedFile`]'s path, tags, partition
/// values, and optional ordering metadata.
fn estimate_owned_narrowed_files_bytes(
    files: &[(usize, PartitionedFile)],
    capacity: usize,
) -> usize {
    let owned_bytes: usize = files.iter().fold(0_usize, |acc, (_, f)| {
        acc.saturating_add(f.object_meta.location.as_ref().len())
            .saturating_add(f.object_meta.e_tag.as_ref().map_or(0, String::len))
            .saturating_add(f.object_meta.version.as_ref().map_or(0, String::len))
            .saturating_add(
                f.partition_values
                    .len()
                    .saturating_mul(size_of::<ScalarValue>().saturating_add(32)),
            )
            .saturating_add(f.ordering.as_ref().map_or(0, |o| {
                o.len()
                    .saturating_mul(size_of::<datafusion::physical_expr::PhysicalSortExpr>())
            }))
    });
    capacity
        .saturating_mul(size_of::<(usize, PartitionedFile)>())
        .saturating_add(owned_bytes)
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
    let file_stats = opened.file_stats()?;
    let struct_fields = opened.footer().dtype().as_struct_fields_opt()?;
    let sum_i128_fn = SumI128.bind(EmptyOptions);

    for (agg_idx, kind) in spec.aggs.iter().enumerate() {
        if matches!(kind, ScalarAggKind::CountStar) {
            let n = i64::try_from(row_count).ok()?;
            acc.states_mut()[agg_idx] = ScalarAggState::Count(n);
            continue;
        }
        let col_idx = kind.col_idx()?;
        let col_name = col_names.get(col_idx)?;
        let col_dtype = struct_fields.field(col_name)?;
        let (col_stats, _) = file_stats.get_by_path(&FieldPath::from_name(col_name.as_str()))?;
        let null_count: u64 = if col_dtype.is_nullable() {
            scalar_to_u64(&exact_file_stat(col_stats, Stat::NullCount)?)?
        } else {
            0
        };
        let non_null = row_count.checked_sub(null_count)?;

        match kind {
            ScalarAggKind::CountStar => unreachable!(),
            ScalarAggKind::Count { .. } => {
                acc.states_mut()[agg_idx] = ScalarAggState::Count(i64::try_from(non_null).ok()?);
            }
            ScalarAggKind::Sum { output_type, .. } => {
                if non_null == 0 {
                    continue;
                }
                let exact_sum_i128 = match col_stats.get(&sum_i128_fn) {
                    VortexPrecision::Exact(s) => scalar_to_i128(&s),
                    VortexPrecision::Inexact(_) | VortexPrecision::Absent => None,
                }
                .or_else(|| {
                    exact_file_stat(col_stats, Stat::Sum).and_then(|s| scalar_to_i128(&s))
                })?;
                match output_type {
                    DataType::Int64 => {
                        let sum = i64::try_from(exact_sum_i128).ok()?;
                        acc.states_mut()[agg_idx] = ScalarAggState::SumI64 {
                            sum,
                            has_value: true,
                        };
                    }
                    DataType::UInt64 => {
                        let sum = u64::try_from(exact_sum_i128).ok()?;
                        acc.states_mut()[agg_idx] = ScalarAggState::SumU64 {
                            sum,
                            has_value: true,
                        };
                    }
                    _ => return None,
                }
            }
            ScalarAggKind::Avg { .. } => {
                if non_null == 0 {
                    continue;
                }
                let exact_sum_i128 = match col_stats.get(&sum_i128_fn) {
                    VortexPrecision::Exact(s) => scalar_to_i128(&s),
                    VortexPrecision::Inexact(_) | VortexPrecision::Absent => None,
                }
                .or_else(|| {
                    exact_file_stat(col_stats, Stat::Sum).and_then(|s| scalar_to_i128(&s))
                })?;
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
            ScalarAggKind::Min { data_type, .. } => {
                if non_null == 0 {
                    continue;
                }
                if matches!(data_type, DataType::Float32 | DataType::Float64) {
                    let nan_cnt = scalar_to_u64(&exact_file_stat(col_stats, Stat::NaNCount)?)?;
                    if nan_cnt != 0 {
                        return None;
                    }
                }
                let min_s = exact_file_stat(col_stats, Stat::Min)?;
                match data_type {
                    DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                        let v = scalar_to_u64(&min_s)?;
                        acc.states_mut()[agg_idx] = ScalarAggState::MinU64 {
                            value: v,
                            has_value: true,
                        };
                    }
                    DataType::Float32 | DataType::Float64 => {
                        let v = scalar_to_f64(&min_s)?;
                        acc.states_mut()[agg_idx] = ScalarAggState::MinF64 {
                            value: v,
                            has_value: true,
                        };
                    }
                    _ => {
                        let v = i64::try_from(scalar_to_i128(&min_s)?).ok()?;
                        acc.states_mut()[agg_idx] = ScalarAggState::MinI64 {
                            value: v,
                            has_value: true,
                        };
                    }
                }
            }
            ScalarAggKind::Max { data_type, .. } => {
                if non_null == 0 {
                    continue;
                }
                if matches!(data_type, DataType::Float32 | DataType::Float64) {
                    let nan_cnt = scalar_to_u64(&exact_file_stat(col_stats, Stat::NaNCount)?)?;
                    if nan_cnt != 0 {
                        return None;
                    }
                }
                let max_s = exact_file_stat(col_stats, Stat::Max)?;
                match data_type {
                    DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                        let v = scalar_to_u64(&max_s)?;
                        acc.states_mut()[agg_idx] = ScalarAggState::MaxU64 {
                            value: v,
                            has_value: true,
                        };
                    }
                    DataType::Float32 | DataType::Float64 => {
                        let v = scalar_to_f64(&max_s)?;
                        acc.states_mut()[agg_idx] = ScalarAggState::MaxF64 {
                            value: v,
                            has_value: true,
                        };
                    }
                    _ => {
                        let v = i64::try_from(scalar_to_i128(&max_s)?).ok()?;
                        acc.states_mut()[agg_idx] = ScalarAggState::MaxI64 {
                            value: v,
                            has_value: true,
                        };
                    }
                }
            }
            ScalarAggKind::MinBytes { .. } => {
                if non_null == 0 {
                    continue;
                }
                let min_s = exact_file_stat(col_stats, Stat::Min)?;
                let len = scalar_bytes_len(&min_s)?;
                file_res
                    .sync_exact(acc.allocated_bytes().saturating_add(len))
                    .ok()?;
                acc.states_mut()[agg_idx] =
                    ScalarAggState::MinBytes(Some(scalar_to_bytes(&min_s)?));
                file_res.sync_exact(acc.allocated_bytes()).ok()?;
            }
            ScalarAggKind::MaxBytes { .. } => {
                if non_null == 0 {
                    continue;
                }
                let max_s = exact_file_stat(col_stats, Stat::Max)?;
                let len = scalar_bytes_len(&max_s)?;
                file_res
                    .sync_exact(acc.allocated_bytes().saturating_add(len))
                    .ok()?;
                acc.states_mut()[agg_idx] =
                    ScalarAggState::MaxBytes(Some(scalar_to_bytes(&max_s)?));
                file_res.sync_exact(acc.allocated_bytes()).ok()?;
            }
        }
    }
    Some(acc)
}

/// Executed integer/decimal stats column for zero-`Vec` per-zone indexing.
enum ExecutedIntCol {
    /// Executed primitive integer array + validity mask.
    Primitive(PrimitiveArray, Mask),
    /// Executed decimal array + validity mask.
    Decimal(DecimalArray, Mask),
}

impl ExecutedIntCol {
    /// Executes `arr` once into a typed integer/decimal column for direct
    /// indexed access across zones.
    fn execute(arr: &VortexArrayRef, exec: &mut ExecutionCtx) -> Option<Self> {
        let len = arr.len();
        let mask = arr.validity().ok()?.execute_mask(len, exec).ok()?;
        match arr.dtype() {
            DType::Primitive(
                PType::I8
                | PType::I16
                | PType::I32
                | PType::I64
                | PType::U8
                | PType::U16
                | PType::U32
                | PType::U64,
                _,
            ) => Some(Self::Primitive(
                arr.clone().execute::<PrimitiveArray>(exec).ok()?,
                mask,
            )),
            DType::Decimal(_, _) => Some(Self::Decimal(
                arr.clone().execute::<DecimalArray>(exec).ok()?,
                mask,
            )),
            _ => None,
        }
    }

    /// Reads zone `idx` as `Option<i128>` (`None` for SQL `NULL`).
    #[inline]
    fn get_i128(&self, idx: usize) -> Option<i128> {
        match self {
            Self::Primitive(p, mask) => {
                if !mask.value(idx) {
                    return None;
                }
                match p.ptype() {
                    PType::I8 => Some(i128::from(p.as_slice::<i8>()[idx])),
                    PType::I16 => Some(i128::from(p.as_slice::<i16>()[idx])),
                    PType::I32 => Some(i128::from(p.as_slice::<i32>()[idx])),
                    PType::I64 => Some(i128::from(p.as_slice::<i64>()[idx])),
                    PType::U8 => Some(i128::from(p.as_slice::<u8>()[idx])),
                    PType::U16 => Some(i128::from(p.as_slice::<u16>()[idx])),
                    PType::U32 => Some(i128::from(p.as_slice::<u32>()[idx])),
                    PType::U64 => Some(i128::from(p.as_slice::<u64>()[idx])),
                    _ => None,
                }
            }
            Self::Decimal(d, mask) => {
                if !mask.value(idx) {
                    return None;
                }
                match d.values_type() {
                    vortex::array::dtype::DecimalType::I8 => {
                        Some(i128::from(d.buffer::<i8>()[idx]))
                    }
                    vortex::array::dtype::DecimalType::I16 => {
                        Some(i128::from(d.buffer::<i16>()[idx]))
                    }
                    vortex::array::dtype::DecimalType::I32 => {
                        Some(i128::from(d.buffer::<i32>()[idx]))
                    }
                    vortex::array::dtype::DecimalType::I64 => {
                        Some(i128::from(d.buffer::<i64>()[idx]))
                    }
                    vortex::array::dtype::DecimalType::I128 => Some(d.buffer::<i128>()[idx]),
                    vortex::array::dtype::DecimalType::I256 => None,
                }
            }
        }
    }
}

/// Executed boolean flag column for zero-`Vec` per-zone indexing.
struct ExecutedBoolCol {
    /// Executed boolean array.
    arr: BoolArray,
    /// Validity mask for [`Self::arr`].
    mask: Mask,
}

impl ExecutedBoolCol {
    /// Executes `arr` once into a [`BoolArray`] + [`Mask`].
    fn execute(arr: &VortexArrayRef, exec: &mut ExecutionCtx) -> Option<Self> {
        let len = arr.len();
        let mask = arr.validity().ok()?.execute_mask(len, exec).ok()?;
        let arr = arr.clone().execute::<BoolArray>(exec).ok()?;
        Some(Self { arr, mask })
    }

    /// Reads zone `idx` as `Option<bool>`.
    #[inline]
    fn get(&self, idx: usize) -> Option<bool> {
        if !self.mask.value(idx) {
            return None;
        }
        Some(self.arr.to_bit_buffer().value(idx))
    }
}

/// Executed `vortex.sum_i128` / `vortex.sum_v2` / `vortex.sum` stats column
/// supporting both partial struct `(sum, overflow, is_empty)` and direct
/// scalar encodings with zero per-zone `Vec` allocations.
enum ExecutedSumCol {
    /// Partial struct `(sum, overflow, is_empty)`.
    PartialStruct {
        /// Outer struct validity mask.
        mask: Mask,
        /// Field 0: integer/decimal sum.
        vals: ExecutedIntCol,
        /// Field 1: overflow flag.
        overflows: Option<ExecutedBoolCol>,
        /// Field 2: empty-zone flag.
        empties: Option<ExecutedBoolCol>,
    },
    /// Direct scalar integer/decimal column.
    Direct(ExecutedIntCol),
}

/// Outcome of reading one zone's sum stat.
enum ZoneSumVal {
    /// Exact integer sum for a non-empty zone.
    Value(i128),
    /// Zone had no non-null values (all-null).
    Empty,
    /// Zone overflowed or lacked exact sum metadata (caller must fall back).
    Unavailable,
}

impl ExecutedSumCol {
    /// Executes `arr` once into an [`ExecutedSumCol`].
    fn execute(arr: &VortexArrayRef, exec: &mut ExecutionCtx) -> Option<Self> {
        let len = arr.len();
        if matches!(arr.dtype(), DType::Struct(..)) {
            let st = arr.clone().execute::<StructArray>(exec).ok()?;
            let mask = st.validity().ok()?.execute_mask(len, exec).ok()?;
            let nfields = st.names().len();
            if nfields == 0 {
                return None;
            }
            let vals = ExecutedIntCol::execute(st.unmasked_field(0), exec)?;
            let overflows = (nfields > 1)
                .then(|| ExecutedBoolCol::execute(st.unmasked_field(1), exec))
                .flatten();
            let empties = (nfields > 2)
                .then(|| ExecutedBoolCol::execute(st.unmasked_field(2), exec))
                .flatten();
            Some(Self::PartialStruct {
                mask,
                vals,
                overflows,
                empties,
            })
        } else {
            Some(Self::Direct(ExecutedIntCol::execute(arr, exec)?))
        }
    }

    /// Reads zone `idx`'s sum stat given `zone_non_null` (exact non-null count).
    #[inline]
    fn get_zone(&self, idx: usize, zone_non_null: u64) -> ZoneSumVal {
        if zone_non_null == 0 {
            return ZoneSumVal::Empty;
        }
        match self {
            Self::PartialStruct {
                mask,
                vals,
                overflows,
                empties,
            } => {
                if !mask.value(idx) {
                    return ZoneSumVal::Unavailable;
                }
                if overflows.as_ref().and_then(|o| o.get(idx)).unwrap_or(false) {
                    return ZoneSumVal::Unavailable;
                }
                if empties.as_ref().and_then(|e| e.get(idx)).unwrap_or(false) {
                    return ZoneSumVal::Empty;
                }
                vals.get_i128(idx)
                    .map_or(ZoneSumVal::Unavailable, ZoneSumVal::Value)
            }
            Self::Direct(vals) => vals
                .get_i128(idx)
                .map_or(ZoneSumVal::Unavailable, ZoneSumVal::Value),
        }
    }
}

/// Finds a stats column index in `names` matching any of `prefixes` (exact or
/// prefix match).
fn find_stats_col(names: &vortex::array::dtype::FieldNames, prefixes: &[&str]) -> Option<usize> {
    names.iter().position(|n| {
        let s = n.as_ref();
        prefixes.iter().any(|p| s == *p || s.starts_with(p))
    })
}

/// Reads and executes one `Zoned` span's stats child (`slot(1)`) into a
/// [`StructArray`], pre-admitting estimated stats decode bytes on `file_res`
/// BEFORE decoding and honoring `cancel`.
///
/// Returns `Ok(None)` when stats are unavailable or `file_res` cannot admit the
/// decode footprint, allowing clean fallback to the ordinary scan path.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
async fn read_zoned_span_stats(
    span_layout: &LayoutRef,
    nzones: usize,
    opened: &vortex::file::VortexFile,
    session: &VortexSession,
    file_res: &mut FusedReservation,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<(StructArray, usize)>> {
    if cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let Ok(Some(stats_layout)) = span_layout.slot(1) else {
        return Ok(None);
    };
    let stats_cols = stats_layout
        .dtype()
        .as_struct_fields_opt()
        .map_or(8, |sf| sf.nfields().max(1));
    let stats_est_bytes = nzones
        .saturating_mul(stats_cols)
        .saturating_mul(64)
        .saturating_add(nzones.div_ceil(8).saturating_mul(stats_cols))
        .max(256);
    let prev_reserved = file_res.reserved();
    if file_res
        .sync_exact(prev_reserved.saturating_add(stats_est_bytes))
        .is_err()
    {
        return Ok(None);
    }
    let Ok(reader) = stats_layout.new_reader(
        Arc::from("scalar_zoned_stats"),
        opened.segment_source(),
        session,
        &LayoutReaderContext::default(),
    ) else {
        let _ = file_res.sync_exact(prev_reserved);
        return Ok(None);
    };
    let Ok(expr) = vortex::expr::root().bind(stats_layout.dtype()) else {
        let _ = file_res.sync_exact(prev_reserved);
        return Ok(None);
    };
    let Ok(eval_fut) = reader.projection_evaluation(
        &(0..nzones as u64),
        &expr,
        vortex::array::MaskFuture::ready(Mask::new_true(nzones)),
    ) else {
        let _ = file_res.sync_exact(prev_reserved);
        return Ok(None);
    };
    let stats_arr = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = file_res.sync_exact(prev_reserved);
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = eval_fut => if let Ok(a) = res {
            a
        } else {
            let _ = file_res.sync_exact(prev_reserved);
            return Ok(None);
        },
    };
    let mut exec = session.create_execution_ctx();
    let Ok(st) = stats_arr.execute::<StructArray>(&mut exec) else {
        let _ = file_res.sync_exact(prev_reserved);
        return Ok(None);
    };
    Ok(Some((st, prev_reserved)))
}

/// Per-column aggregated summary computed by walking a column's `Zoned` spans
/// slot-by-slot without allocating intermediate span vectors.
#[derive(Default)]
struct ZonedColSummary {
    /// Total non-null rows across all zones.
    non_null_count: u64,
    /// Running exact 128-bit integer sum across all zones (when requested).
    sum_i128: i128,
    /// Whether at least one non-null value was seen.
    has_non_null: bool,
    /// Minimum signed/unsigned/float/byte value accumulated across zones.
    min_i64: Option<i64>,
    /// Maximum signed value accumulated across zones.
    max_i64: Option<i64>,
    /// Minimum unsigned value accumulated across zones.
    min_u64: Option<u64>,
    /// Maximum unsigned value accumulated across zones.
    max_u64: Option<u64>,
    /// Minimum float value accumulated across zones.
    min_f64: Option<f64>,
    /// Maximum float value accumulated across zones.
    max_f64: Option<f64>,
    /// Minimum byte slice accumulated across zones.
    min_bytes: Option<Vec<u8>>,
    /// Maximum byte slice accumulated across zones.
    max_bytes: Option<Vec<u8>>,
}

/// Requirements for one column during an unfiltered `Zoned` summary walk.
struct ZonedColReqs {
    /// Column needs exact `sum_i128` / `sum`.
    need_sum: bool,
    /// Column needs exact `min`.
    need_min: bool,
    /// Column needs exact `max`.
    need_max: bool,
    /// Logical Arrow [`DataType`] of this column.
    data_type: DataType,
}

/// Walks `layout` slot-by-slot (zero `Vec<ZonedLayoutSpan>` allocation) and
/// accumulates exact `Zoned` statistics for one column into `summary`.
///
/// Returns `Ok(true)` when `layout` has complete contiguous `Zoned` coverage
/// with exact stats for every requirement in `reqs`; `Ok(false)` on any
/// missing, truncated, or overflowed zone so the caller falls back cleanly.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
/// Per-column state threaded through [`crate::vortex::evidence::visit_zoned_spans_async`]
/// by [`walk_unfiltered_col_zoned`].
struct UnfilteredZonedWalkCtx<'a> {
    /// Opened Vortex file backing the column's `Zoned` stats segments.
    opened: &'a vortex::file::VortexFile,
    /// Vortex session for executing decoded stats arrays.
    session: &'a VortexSession,
    /// Required stats for this column's aggregates.
    reqs: &'a ZonedColReqs,
    /// Running exact summary updated across all contiguous spans.
    summary: &'a mut ZonedColSummary,
    /// Per-file memory reservation governing stats decode scratch.
    file_res: &'a mut FusedReservation,
    /// Cooperative query cancellation token.
    cancel: &'a CancellationToken,
}

/// Processes one `Zoned` leaf span for [`walk_unfiltered_col_zoned`].
fn visit_unfiltered_zoned_span<'a>(
    ctx: &'a mut UnfilteredZonedWalkCtx<'_>,
    span: crate::vortex::evidence::ZonedSpan<'a>,
) -> futures_util::future::BoxFuture<'a, DataFusionResult<bool>> {
    Box::pin(async move {
        let cancel = ctx.cancel;
        let opened = ctx.opened;
        let session = ctx.session;
        let reqs = ctx.reqs;
        let summary = &mut *ctx.summary;
        let file_res = &mut *ctx.file_res;
        let layout = span.layout;
        let zone_len = span.zone_len;
        let nzones = span.nzones;
        let span_rows = span.row_count;

        if cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let Some((stats, mut prev_reserved)) =
            read_zoned_span_stats(layout, nzones, opened, session, file_res, cancel).await?
        else {
            return Ok(false);
        };
        let mut exec = session.create_execution_ctx();
        let names = stats.names();
        let col_nullable = layout.dtype().is_nullable();

        let null_col = if col_nullable {
            let Some(idx) = find_stats_col(names, &["null_count", "vortex.null_count"]) else {
                return Ok(false);
            };
            let Some(c) = ExecutedIntCol::execute(stats.unmasked_field(idx), &mut exec) else {
                return Ok(false);
            };
            Some(c)
        } else {
            None
        };

        let sum_col = if reqs.need_sum {
            let idx = find_stats_col(names, &["vortex.sum_i128"])
                .or_else(|| find_stats_col(names, &["vortex.sum_v2"]))
                .or_else(|| find_stats_col(names, &["sum", "vortex.sum"]));
            let Some(idx) = idx else {
                return Ok(false);
            };
            let Some(c) = ExecutedSumCol::execute(stats.unmasked_field(idx), &mut exec) else {
                return Ok(false);
            };
            Some(c)
        } else {
            None
        };

        let is_float = matches!(reqs.data_type, DataType::Float32 | DataType::Float64);
        let is_bytes = matches!(
            reqs.data_type,
            DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView
        );
        let is_unsigned = matches!(
            reqs.data_type,
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64
        );

        let nan_col = if is_float && (reqs.need_min || reqs.need_max) {
            let Some(idx) = find_stats_col(names, &["nan_count", "vortex.nan_count"]) else {
                return Ok(false);
            };
            let Some(c) = ExecutedIntCol::execute(stats.unmasked_field(idx), &mut exec) else {
                return Ok(false);
            };
            Some(c)
        } else {
            None
        };

        let min_trunc_col = if reqs.need_min {
            find_stats_col(names, &["min_is_truncated"])
                .and_then(|i| ExecutedBoolCol::execute(stats.unmasked_field(i), &mut exec))
        } else {
            None
        };
        let max_trunc_col = if reqs.need_max {
            find_stats_col(names, &["max_is_truncated"])
                .and_then(|i| ExecutedBoolCol::execute(stats.unmasked_field(i), &mut exec))
        } else {
            None
        };

        let min_int_col = if reqs.need_min && !is_float && !is_bytes {
            let Some(idx) = find_stats_col(names, &["min", "vortex.min", "vortex.bounded_min"])
            else {
                return Ok(false);
            };
            let Some(c) = ExecutedIntCol::execute(stats.unmasked_field(idx), &mut exec) else {
                return Ok(false);
            };
            Some(c)
        } else {
            None
        };
        let max_int_col = if reqs.need_max && !is_float && !is_bytes {
            let Some(idx) = find_stats_col(names, &["max", "vortex.max", "vortex.bounded_max"])
            else {
                return Ok(false);
            };
            let Some(c) = ExecutedIntCol::execute(stats.unmasked_field(idx), &mut exec) else {
                return Ok(false);
            };
            Some(c)
        } else {
            None
        };

        let min_float_col = if reqs.need_min && is_float {
            let Some(idx) = find_stats_col(names, &["min", "vortex.min"]) else {
                return Ok(false);
            };
            let arr = stats.unmasked_field(idx);
            if !matches!(arr.dtype(), DType::Primitive(PType::F32 | PType::F64, _)) {
                return Ok(false);
            }
            let Ok(mask) = arr
                .validity()
                .and_then(|v| v.execute_mask(arr.len(), &mut exec))
            else {
                return Ok(false);
            };
            let Ok(prim) = arr.clone().execute::<PrimitiveArray>(&mut exec) else {
                return Ok(false);
            };
            Some((prim, mask))
        } else {
            None
        };
        let max_float_col = if reqs.need_max && is_float {
            let Some(idx) = find_stats_col(names, &["max", "vortex.max"]) else {
                return Ok(false);
            };
            let arr = stats.unmasked_field(idx);
            if !matches!(arr.dtype(), DType::Primitive(PType::F32 | PType::F64, _)) {
                return Ok(false);
            }
            let Ok(mask) = arr
                .validity()
                .and_then(|v| v.execute_mask(arr.len(), &mut exec))
            else {
                return Ok(false);
            };
            let Ok(prim) = arr.clone().execute::<PrimitiveArray>(&mut exec) else {
                return Ok(false);
            };
            Some((prim, mask))
        } else {
            None
        };

        let min_bytes_col = if reqs.need_min && is_bytes {
            let Some(idx) = find_stats_col(names, &["min", "vortex.min"]) else {
                return Ok(false);
            };
            let arr = stats.unmasked_field(idx);
            if !matches!(arr.dtype(), DType::Utf8(_) | DType::Binary(_)) {
                return Ok(false);
            }
            let Ok(mask) = arr
                .validity()
                .and_then(|v| v.execute_mask(arr.len(), &mut exec))
            else {
                return Ok(false);
            };
            let Ok(vbv) = arr.clone().execute::<VarBinViewArray>(&mut exec) else {
                return Ok(false);
            };
            Some((vbv, mask))
        } else {
            None
        };
        let max_bytes_col = if reqs.need_max && is_bytes {
            let Some(idx) = find_stats_col(names, &["max", "vortex.max"]) else {
                return Ok(false);
            };
            let arr = stats.unmasked_field(idx);
            if !matches!(arr.dtype(), DType::Utf8(_) | DType::Binary(_)) {
                return Ok(false);
            }
            let Ok(mask) = arr
                .validity()
                .and_then(|v| v.execute_mask(arr.len(), &mut exec))
            else {
                return Ok(false);
            };
            let Ok(vbv) = arr.clone().execute::<VarBinViewArray>(&mut exec) else {
                return Ok(false);
            };
            Some((vbv, mask))
        } else {
            None
        };

        for z in 0..nzones {
            let z_start = (z as u64).saturating_mul(zone_len as u64);
            let z_end = z_start.saturating_add(zone_len as u64).min(span_rows);
            let z_rows = z_end.saturating_sub(z_start);
            if z_rows == 0 {
                continue;
            }
            let nc = if let Some(ref c) = null_col {
                let Some(v) = c.get_i128(z).and_then(|x| u64::try_from(x).ok()) else {
                    return Ok(false);
                };
                v
            } else {
                0
            };
            let Some(z_non_null) = z_rows.checked_sub(nc) else {
                return Ok(false);
            };
            summary.non_null_count = summary.non_null_count.saturating_add(z_non_null);
            if z_non_null == 0 {
                continue;
            }
            summary.has_non_null = true;

            if let Some(ref sc) = sum_col {
                match sc.get_zone(z, z_non_null) {
                    ZoneSumVal::Value(v) => {
                        let Some(next) = summary.sum_i128.checked_add(v) else {
                            return Ok(false);
                        };
                        summary.sum_i128 = next;
                    }
                    ZoneSumVal::Empty => {}
                    ZoneSumVal::Unavailable => return Ok(false),
                }
            }

            if let Some(ref nc_col) = nan_col {
                let Some(nans) = nc_col.get_i128(z) else {
                    return Ok(false);
                };
                if nans != 0 {
                    return Ok(false);
                }
            }

            if reqs.need_min
                && min_trunc_col
                    .as_ref()
                    .and_then(|c| c.get(z))
                    .unwrap_or(false)
            {
                return Ok(false);
            }
            if reqs.need_max
                && max_trunc_col
                    .as_ref()
                    .and_then(|c| c.get(z))
                    .unwrap_or(false)
            {
                return Ok(false);
            }

            if let Some(ref mc) = min_int_col {
                let Some(v) = mc.get_i128(z) else {
                    return Ok(false);
                };
                if is_unsigned {
                    let Ok(u) = u64::try_from(v) else {
                        return Ok(false);
                    };
                    summary.min_u64 = Some(summary.min_u64.map_or(u, |cur| cur.min(u)));
                } else {
                    let Ok(i) = i64::try_from(v) else {
                        return Ok(false);
                    };
                    summary.min_i64 = Some(summary.min_i64.map_or(i, |cur| cur.min(i)));
                }
            }
            if let Some(ref mc) = max_int_col {
                let Some(v) = mc.get_i128(z) else {
                    return Ok(false);
                };
                if is_unsigned {
                    let Ok(u) = u64::try_from(v) else {
                        return Ok(false);
                    };
                    summary.max_u64 = Some(summary.max_u64.map_or(u, |cur| cur.max(u)));
                } else {
                    let Ok(i) = i64::try_from(v) else {
                        return Ok(false);
                    };
                    summary.max_i64 = Some(summary.max_i64.map_or(i, |cur| cur.max(i)));
                }
            }
            if let Some((ref prim, ref mask)) = min_float_col {
                if !mask.value(z) {
                    return Ok(false);
                }
                let v = match prim.ptype() {
                    PType::F32 => f64::from(prim.as_slice::<f32>()[z]),
                    PType::F64 => prim.as_slice::<f64>()[z],
                    _ => return Ok(false),
                };
                summary.min_f64 = Some(
                    summary
                        .min_f64
                        .map_or(v, |cur| if v.total_cmp(&cur).is_lt() { v } else { cur }),
                );
            }
            if let Some((ref prim, ref mask)) = max_float_col {
                if !mask.value(z) {
                    return Ok(false);
                }
                let v = match prim.ptype() {
                    PType::F32 => f64::from(prim.as_slice::<f32>()[z]),
                    PType::F64 => prim.as_slice::<f64>()[z],
                    _ => return Ok(false),
                };
                summary.max_f64 = Some(
                    summary
                        .max_f64
                        .map_or(v, |cur| if v.total_cmp(&cur).is_gt() { v } else { cur }),
                );
            }
            if let Some((ref vbv, ref mask)) = min_bytes_col {
                if !mask.value(z) {
                    return Ok(false);
                }
                let b = vbv.bytes_at(z);
                let update = summary
                    .min_bytes
                    .as_deref()
                    .is_none_or(|cur| b.as_slice() < cur);
                if update {
                    let old_cap = summary.min_bytes.as_ref().map_or(0, Vec::capacity);
                    if file_res
                        .sync_exact(file_res.reserved().saturating_add(b.len()))
                        .is_err()
                    {
                        return Ok(false);
                    }
                    let owned = b.to_vec();
                    let new_cap = owned.capacity();
                    summary.min_bytes = Some(owned);
                    prev_reserved = prev_reserved
                        .saturating_sub(old_cap)
                        .saturating_add(new_cap);
                    let _ = file_res.sync_exact(file_res.reserved().saturating_sub(old_cap));
                }
            }
            if let Some((ref vbv, ref mask)) = max_bytes_col {
                if !mask.value(z) {
                    return Ok(false);
                }
                let b = vbv.bytes_at(z);
                let update = summary
                    .max_bytes
                    .as_deref()
                    .is_none_or(|cur| b.as_slice() > cur);
                if update {
                    let old_cap = summary.max_bytes.as_ref().map_or(0, Vec::capacity);
                    if file_res
                        .sync_exact(file_res.reserved().saturating_add(b.len()))
                        .is_err()
                    {
                        return Ok(false);
                    }
                    let owned = b.to_vec();
                    let new_cap = owned.capacity();
                    summary.max_bytes = Some(owned);
                    prev_reserved = prev_reserved
                        .saturating_sub(old_cap)
                        .saturating_add(new_cap);
                    let _ = file_res.sync_exact(file_res.reserved().saturating_sub(old_cap));
                }
            }
        }
        drop(null_col);
        drop(sum_col);
        drop(nan_col);
        drop(min_trunc_col);
        drop(max_trunc_col);
        drop(min_int_col);
        drop(max_int_col);
        drop(min_float_col);
        drop(max_float_col);
        drop(min_bytes_col);
        drop(max_bytes_col);
        drop(stats);
        let _ = file_res.sync_exact(prev_reserved);
        Ok(true)
    })
}

/// Walks every `Zoned` leaf span beneath `layout` via the canonical
/// [`crate::vortex::evidence::visit_zoned_spans_async`] walker and accumulates
/// exact unfiltered statistics into `summary`.
///
/// Returns `Ok(true)` when `layout` has complete contiguous `Zoned` coverage
/// with exact stats for every requirement in `reqs`; `Ok(false)` on any
/// missing, truncated, or overflowed zone so the caller falls back cleanly.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
async fn walk_unfiltered_col_zoned(
    layout: &LayoutRef,
    opened: &vortex::file::VortexFile,
    session: &VortexSession,
    reqs: &ZonedColReqs,
    summary: &mut ZonedColSummary,
    file_res: &mut FusedReservation,
    cancel: &CancellationToken,
) -> DataFusionResult<bool> {
    if cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut ctx = UnfilteredZonedWalkCtx {
        opened,
        session,
        reqs,
        summary,
        file_res,
        cancel,
    };
    crate::vortex::evidence::visit_zoned_spans_async(layout, &mut ctx, &visit_unfiltered_zoned_span)
        .await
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

        let mut need_sum = false;
        let mut need_min = false;
        let mut need_max = false;
        let Some(data_type) = spec.aggs[agg_indices[0]].input_type().cloned() else {
            return Ok(None);
        };
        for &agg_idx in agg_indices {
            match &spec.aggs[agg_idx] {
                ScalarAggKind::Sum { .. } | ScalarAggKind::Avg { .. } => need_sum = true,
                ScalarAggKind::Min { .. } | ScalarAggKind::MinBytes { .. } => need_min = true,
                ScalarAggKind::Max { .. } | ScalarAggKind::MaxBytes { .. } => need_max = true,
                ScalarAggKind::Count { .. } | ScalarAggKind::CountStar => {}
            }
        }
        let reqs = ZonedColReqs {
            need_sum,
            need_min,
            need_max,
            data_type,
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

        for &agg_idx in agg_indices {
            match &spec.aggs[agg_idx] {
                ScalarAggKind::CountStar => {}
                ScalarAggKind::Count { .. } => {
                    let Ok(n) = i64::try_from(summary.non_null_count) else {
                        return Ok(None);
                    };
                    acc.states_mut()[agg_idx] = ScalarAggState::Count(n);
                }
                ScalarAggKind::Sum { output_type, .. } => {
                    if !summary.has_non_null {
                        continue;
                    }
                    match output_type {
                        DataType::Int64 => {
                            let Ok(sum) = i64::try_from(summary.sum_i128) else {
                                return Ok(None);
                            };
                            acc.states_mut()[agg_idx] = ScalarAggState::SumI64 {
                                sum,
                                has_value: true,
                            };
                        }
                        DataType::UInt64 => {
                            let Ok(sum) = u64::try_from(summary.sum_i128) else {
                                return Ok(None);
                            };
                            acc.states_mut()[agg_idx] = ScalarAggState::SumU64 {
                                sum,
                                has_value: true,
                            };
                        }
                        _ => return Ok(None),
                    }
                }
                ScalarAggKind::Avg { .. } => {
                    if !summary.has_non_null {
                        continue;
                    }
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
                ScalarAggKind::Min { data_type, .. } => {
                    if !summary.has_non_null {
                        continue;
                    }
                    match data_type {
                        DataType::UInt8
                        | DataType::UInt16
                        | DataType::UInt32
                        | DataType::UInt64 => {
                            let Some(value) = summary.min_u64 else {
                                return Ok(None);
                            };
                            acc.states_mut()[agg_idx] = ScalarAggState::MinU64 {
                                value,
                                has_value: true,
                            };
                        }
                        DataType::Float32 | DataType::Float64 => {
                            let Some(value) = summary.min_f64 else {
                                return Ok(None);
                            };
                            acc.states_mut()[agg_idx] = ScalarAggState::MinF64 {
                                value,
                                has_value: true,
                            };
                        }
                        _ => {
                            let Some(value) = summary.min_i64 else {
                                return Ok(None);
                            };
                            acc.states_mut()[agg_idx] = ScalarAggState::MinI64 {
                                value,
                                has_value: true,
                            };
                        }
                    }
                }
                ScalarAggKind::Max { data_type, .. } => {
                    if !summary.has_non_null {
                        continue;
                    }
                    match data_type {
                        DataType::UInt8
                        | DataType::UInt16
                        | DataType::UInt32
                        | DataType::UInt64 => {
                            let Some(value) = summary.max_u64 else {
                                return Ok(None);
                            };
                            acc.states_mut()[agg_idx] = ScalarAggState::MaxU64 {
                                value,
                                has_value: true,
                            };
                        }
                        DataType::Float32 | DataType::Float64 => {
                            let Some(value) = summary.max_f64 else {
                                return Ok(None);
                            };
                            acc.states_mut()[agg_idx] = ScalarAggState::MaxF64 {
                                value,
                                has_value: true,
                            };
                        }
                        _ => {
                            let Some(value) = summary.max_i64 else {
                                return Ok(None);
                            };
                            acc.states_mut()[agg_idx] = ScalarAggState::MaxI64 {
                                value,
                                has_value: true,
                            };
                        }
                    }
                }
                ScalarAggKind::MinBytes { .. } => {
                    if !summary.has_non_null {
                        continue;
                    }
                    let Some(ref bytes) = summary.min_bytes else {
                        return Ok(None);
                    };
                    if file_res
                        .sync_exact(file_res.reserved().saturating_add(bytes.len()))
                        .is_err()
                    {
                        return Ok(None);
                    }
                    acc.states_mut()[agg_idx] = ScalarAggState::MinBytes(Some(bytes.clone()));
                }
                ScalarAggKind::MaxBytes { .. } => {
                    if !summary.has_non_null {
                        continue;
                    }
                    let Some(ref bytes) = summary.max_bytes else {
                        return Ok(None);
                    };
                    if file_res
                        .sync_exact(file_res.reserved().saturating_add(bytes.len()))
                        .is_err()
                    {
                        return Ok(None);
                    }
                    acc.states_mut()[agg_idx] = ScalarAggState::MaxBytes(Some(bytes.clone()));
                }
            }
        }
    }

    Ok(Some(acc))
}

/// Appends a mixed-zone row range `range` into `mixed_ranges`, coalescing with
/// the immediately preceding range when contiguous and pre-admitting worst-case
/// geometric capacity growth on `file_res` BEFORE pushing.
///
/// Returns `false` if `file_res` cannot admit the growth.
#[inline]
fn push_coalesced_range(
    mixed_ranges: &mut Vec<Range<u64>>,
    range: Range<u64>,
    file_res: &mut FusedReservation,
) -> bool {
    if range.start >= range.end {
        return true;
    }
    if let Some(last) = mixed_ranges.last_mut()
        && last.end == range.start
    {
        last.end = range.end;
        return true;
    }
    if mixed_ranges.len() == mixed_ranges.capacity() {
        let cur_cap = mixed_ranges.capacity();
        let next_cap = cur_cap.saturating_mul(2).max(4);
        let delta_bytes = next_cap
            .saturating_sub(cur_cap)
            .saturating_mul(size_of::<Range<u64>>());
        if file_res
            .sync_exact(file_res.reserved().saturating_add(delta_bytes))
            .is_err()
        {
            return false;
        }
    }
    mixed_ranges.push(range);
    true
}

/// Walks `layout` slot-by-slot for `SELECT COUNT(*) ... WHERE col <> 0`,
/// accumulating exact counts for all-zero (`0`) and all-nonzero
/// (`zone_rows - null_count`) zones into `exact_count` and collecting only
/// mixed/unknown zones into `mixed_ranges` (pre-admitting stats decode and
/// range-vector growth on `file_res` BEFORE allocating).
///
/// Returns `Ok(true)` when `layout` has complete contiguous `Zoned` coverage of
/// `layout.row_count()`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
/// Per-column state threaded through [`crate::vortex::evidence::visit_zoned_spans_async`]
/// by [`walk_not_eq_zero_zoned`].
struct NotEqZeroZonedWalkCtx<'a> {
    /// Opened Vortex file backing the column's `Zoned` stats segments.
    opened: &'a vortex::file::VortexFile,
    /// Vortex session for executing decoded stats arrays.
    session: &'a VortexSession,
    /// Exact count of non-zero rows from fully classified zones.
    exact_count: &'a mut u64,
    /// Coalesced file-relative row ranges for mixed/unknown zones.
    mixed_ranges: &'a mut Vec<Range<u64>>,
    /// Per-file memory reservation governing stats decode scratch and ranges.
    file_res: &'a mut FusedReservation,
    /// Cooperative query cancellation token.
    cancel: &'a CancellationToken,
}

/// Processes one `Zoned` leaf span for [`walk_not_eq_zero_zoned`].
fn visit_not_eq_zero_zoned_span<'a>(
    ctx: &'a mut NotEqZeroZonedWalkCtx<'_>,
    span: crate::vortex::evidence::ZonedSpan<'a>,
) -> futures_util::future::BoxFuture<'a, DataFusionResult<bool>> {
    Box::pin(async move {
        let cancel = ctx.cancel;
        let opened = ctx.opened;
        let session = ctx.session;
        let exact_count = &mut *ctx.exact_count;
        let mixed_ranges = &mut *ctx.mixed_ranges;
        let file_res = &mut *ctx.file_res;
        let layout = span.layout;
        let row_offset = span.row_offset;
        let zone_len = span.zone_len;
        let nzones = span.nzones;
        let span_rows = span.row_count;

        if cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let Some((stats, prev_reserved)) =
            read_zoned_span_stats(layout, nzones, opened, session, file_res, cancel).await?
        else {
            return Ok(false);
        };
        let stats_delta = file_res.reserved().saturating_sub(prev_reserved);
        let mut exec = session.create_execution_ctx();
        let names = stats.names();
        let col_nullable = layout.dtype().is_nullable();
        let min_col = find_stats_col(names, &["min", "vortex.min", "vortex.bounded_min"])
            .and_then(|i| ExecutedIntCol::execute(stats.unmasked_field(i), &mut exec));
        let max_col = find_stats_col(names, &["max", "vortex.max", "vortex.bounded_max"])
            .and_then(|i| ExecutedIntCol::execute(stats.unmasked_field(i), &mut exec));
        let null_col = if col_nullable {
            find_stats_col(names, &["null_count", "vortex.null_count"])
                .and_then(|i| ExecutedIntCol::execute(stats.unmasked_field(i), &mut exec))
        } else {
            None
        };

        let span_end = row_offset.saturating_add(span_rows);
        let mut span_ok = true;
        for z in 0..nzones {
            let z_start = row_offset.saturating_add((z as u64).saturating_mul(zone_len as u64));
            let z_end = z_start.saturating_add(zone_len as u64).min(span_end);
            let z_rows = z_end.saturating_sub(z_start);
            if z_rows == 0 {
                continue;
            }
            let nc = if col_nullable {
                null_col
                    .as_ref()
                    .and_then(|c| c.get_i128(z))
                    .and_then(|v| u64::try_from(v).ok())
            } else {
                Some(0)
            };
            if nc == Some(z_rows) {
                // All-null zone: `NULL <> 0` is false for every row.
                continue;
            }
            let min_v = min_col.as_ref().and_then(|c| c.get_i128(z));
            let max_v = max_col.as_ref().and_then(|c| c.get_i128(z));
            if min_v == Some(0) && max_v == Some(0) {
                // All non-null values in this zone are 0.
                continue;
            }
            if (min_v.is_some_and(|m| m > 0) || max_v.is_some_and(|m| m < 0))
                && let Some(nulls) = nc
                && let Some(non_null) = z_rows.checked_sub(nulls)
            {
                // Every non-null value in this zone is strictly non-zero.
                *exact_count = exact_count.saturating_add(non_null);
                continue;
            }
            // Mixed or unknown zone: decode only this zone's row range.
            if !push_coalesced_range(mixed_ranges, z_start..z_end, file_res) {
                span_ok = false;
                break;
            }
        }
        drop(min_col);
        drop(max_col);
        drop(null_col);
        drop(stats);
        let _ = file_res.sync_exact(file_res.reserved().saturating_sub(stats_delta));
        Ok(span_ok)
    })
}

/// Walks every `Zoned` leaf span beneath `layout` via the canonical
/// [`crate::vortex::evidence::visit_zoned_spans_async`] walker for `col <> 0`,
/// accumulating exact non-zero counts and coalesced mixed-zone row ranges.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
async fn walk_not_eq_zero_zoned(
    layout: &LayoutRef,
    opened: &vortex::file::VortexFile,
    session: &VortexSession,
    exact_count: &mut u64,
    mixed_ranges: &mut Vec<Range<u64>>,
    file_res: &mut FusedReservation,
    cancel: &CancellationToken,
) -> DataFusionResult<bool> {
    if cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    let mut ctx = NotEqZeroZonedWalkCtx {
        opened,
        session,
        exact_count,
        mixed_ranges,
        file_res,
        cancel,
    };
    crate::vortex::evidence::visit_zoned_spans_async(
        layout,
        &mut ctx,
        &visit_not_eq_zero_zoned_span,
    )
    .await
}

/// Outcome of attempting to answer one file via exact `Zoned` / file stats.
enum FileZonedOutcome {
    /// Entire file answered with exact accumulator contribution (no scan needed),
    /// paired with the reservation keeping `acc` governed until merged & dropped.
    Exact(ScalarAggAccumulator, FusedReservation),
    /// Part of the file was answered (`acc`), and only `narrowed_file` (with
    /// `VortexAccessPlan` row ranges for mixed zones) must be scanned.
    Partial {
        /// Exact contribution from skipped all-zero / all-nonzero zones.
        acc: ScalarAggAccumulator,
        /// Reservation governing `acc` (and any retained mixed-range bytes) until
        /// merged and dropped.
        file_res: FusedReservation,
        /// Retained bytes for `narrowed_file`'s mixed-range `VortexAccessPlan`.
        mixed_ranges_bytes: usize,
        /// Original `group_idx` for scan metrics.
        group_idx: usize,
        /// File narrowed to ONLY mixed zones.
        narrowed_file: PartitionedFile,
    },
    /// File could not be answered from stats; scan it unchanged.
    Fallback(usize, PartitionedFile),
}

/// Evaluates one coalesced [`PartitionedFile`] under `plan`, pre-admitting all
/// stats decoding, mixed-range growth, and per-file accumulator state on `pool`
/// BEFORE allocating, and returning exact stats contribution, narrowed
/// mixed-zone fallback, or full-file fallback.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `cancel` fires.
#[expect(
    clippy::too_many_arguments,
    reason = "file summarizer binds file metadata, plan, spec, session, object store, memory pool, and cancel"
)]
async fn try_summarize_file(
    group_idx: usize,
    file: PartitionedFile,
    plan: &ZonedScalarPlan,
    spec: &FusedScalarSpec,
    session: &VortexSession,
    object_store: &Arc<dyn ObjectStore>,
    pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<FileZonedOutcome> {
    if cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    if file.range.is_some() || file.extensions.get::<VortexAccessPlan>().is_some() {
        return Ok(FileZonedOutcome::Fallback(group_idx, file));
    }

    let open_fut =
        crate::oracle::vortex_scan::open_session_vortex_file(session, object_store, &file);
    let opened = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        res = open_fut => match res {
            Ok(f) => f,
            Err(err) => {
                cancel.cancel();
                return Err(err);
            }
        },
    };

    let mut file_res = FusedReservation::new("FusedScalarAggregateExec[zoned_file]", pool);
    let initial_acc_bytes = spec.aggs.len().saturating_mul(size_of::<ScalarAggState>());
    let row_count = opened.row_count();
    if row_count == 0 {
        if file_res.sync_exact(initial_acc_bytes).is_err() {
            return Ok(FileZonedOutcome::Fallback(group_idx, file));
        }
        return Ok(FileZonedOutcome::Exact(
            ScalarAggAccumulator::new(&spec.aggs),
            file_res,
        ));
    }

    match plan {
        ZonedScalarPlan::Unfiltered { col_names } => {
            if let Some(acc) =
                try_answer_unfiltered_from_file_stats(&opened, spec, col_names, &mut file_res)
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
                &opened,
                session,
                spec,
                col_names,
                &mut file_res,
                cancel,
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
        ZonedScalarPlan::CountNotEqZero { col_name } => {
            // 1. Check file-level stats first (zero segment I/O).
            if let Some(file_stats) = opened.file_stats()
                && let Some(struct_fields) = opened.footer().dtype().as_struct_fields_opt()
                && let Some(col_dtype) = struct_fields.field(col_name)
                && let Some((col_stats, _)) =
                    file_stats.get_by_path(&FieldPath::from_name(col_name.as_str()))
            {
                let nc = if col_dtype.is_nullable() {
                    exact_file_stat(col_stats, Stat::NullCount).and_then(|s| scalar_to_u64(&s))
                } else {
                    Some(0_u64)
                };
                if nc == Some(row_count) {
                    if file_res.sync_exact(initial_acc_bytes).is_err() {
                        return Ok(FileZonedOutcome::Fallback(group_idx, file));
                    }
                    return Ok(FileZonedOutcome::Exact(
                        ScalarAggAccumulator::new(&spec.aggs),
                        file_res,
                    ));
                }
                let min_v = exact_file_stat(col_stats, Stat::Min).and_then(|s| scalar_to_i128(&s));
                let max_v = exact_file_stat(col_stats, Stat::Max).and_then(|s| scalar_to_i128(&s));
                if min_v == Some(0) && max_v == Some(0) {
                    if file_res.sync_exact(initial_acc_bytes).is_err() {
                        return Ok(FileZonedOutcome::Fallback(group_idx, file));
                    }
                    return Ok(FileZonedOutcome::Exact(
                        ScalarAggAccumulator::new(&spec.aggs),
                        file_res,
                    ));
                }
                if (min_v.is_some_and(|m| m > 0) || max_v.is_some_and(|m| m < 0))
                    && let Some(nulls) = nc
                    && let Some(non_null) = row_count.checked_sub(nulls)
                    && let Ok(cnt) = i64::try_from(non_null)
                {
                    if file_res.sync_exact(initial_acc_bytes).is_err() {
                        return Ok(FileZonedOutcome::Fallback(group_idx, file));
                    }
                    let mut acc = ScalarAggAccumulator::new(&spec.aggs);
                    for s in acc.states_mut() {
                        *s = ScalarAggState::Count(cnt);
                    }
                    return Ok(FileZonedOutcome::Exact(acc, file_res));
                }
            }

            // 2. Walk per-zone `Zoned` layout stats, decoding ONLY mixed zones.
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
                &opened,
                session,
                &mut exact_count,
                &mut mixed_ranges,
                &mut file_res,
                cancel,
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
            let mut acc = ScalarAggAccumulator::new(&spec.aggs);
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
}

/// Runs the scalar scan across bounded parallel [`MorselScheduler`] +
/// [`tokio::task::JoinSet`] workers (restricted to `partition_filter`'s file
/// group in `Partial` mode, sharing one execution-wide `target_partitions`
/// worker budget across all `Partial` partitions) and emits the single-row
/// result [`arrow::record_batch::RecordBatch`].
///
/// Collects all bounded seed morsels (`W = worker_budget.min(morsels.len())`)
/// before spawning any worker so early workers cannot steal sibling seeds and
/// shrink effective parallelism. Signals an execution-local child
/// [`CancellationToken`] before aborting and draining all sibling workers on
/// any error, cancellation, or drop so CPU loops exit promptly and all governed
/// memory reservations settle deterministically to zero.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on cancellation or worker join/scan
/// failure, [`DataFusionError::ResourcesExhausted`] if memory admission fails,
/// or any object-store / Arrow emission error.
async fn execute_scalar_scan(
    spec: Arc<FusedScalarSpec>,
    context: Arc<TaskContext>,
    partition_filter: Option<usize>,
    partial_worker_sem: Arc<OnceLock<Arc<Semaphore>>>,
    work_diag: Option<WorkDiagnosticCounts>,
    substrate: ScalarSubstrateMetrics,
) -> DataFusionResult<(arrow::record_batch::RecordBatch, FusedReservation)> {
    let pool = Arc::clone(context.memory_pool());
    let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
        .ok()
        .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));

    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(&pool)),
    );

    let exec_cancel = attempt_cancel
        .as_ref()
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    let _cancel_guard = CancelOnDropGuard(exec_cancel.clone());

    if exec_cancel.is_cancelled() {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }

    let scoped_config = scoped_file_scan_config(&spec.file_scan_config, partition_filter);
    let has_files = scoped_config
        .file_groups
        .iter()
        .any(|fg| !fg.files().is_empty());

    if !has_files {
        return emit_empty_scalar_batch(&spec, &pool);
    }

    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;

    let target_partitions = context.session_config().target_partitions().max(1);
    let (worker_budget, needs_partial_gate) =
        resolve_worker_budget(&spec, partition_filter, target_partitions);
    let _partial_permit = if needs_partial_gate {
        Some(
            acquire_partial_worker_permit(&partial_worker_sem, target_partitions, &exec_cancel)
                .await?,
        )
    } else {
        None
    };

    let mut final_acc: Option<ScalarAggAccumulator> = None;
    let mut final_reservation: Option<FusedReservation> = None;

    // Exact `Zoned` / file-stats summary fast path (`Q01`/`Q02`/`Q03`):
    // pre-admit coalescing, fallback-group, and accumulator memory on `pool`
    // BEFORE allocating; fall back cleanly to the ordinary scan path on
    // `ResourcesExhausted` with zero leaked reservation.
    let mut scan_config = scoped_config;
    let mut retained_zoned_sched_res: Option<FusedReservation> = None;
    let mut retained_mixed_bytes_for_scan = 0_usize;
    let mut partial_narrowed_files: Vec<(usize, PartitionedFile)> = Vec::new();
    let mut has_morsel_files = true;
    if let Some(zoned_plan) = classify_zoned_scalar_plan(&spec) {
        let sched_est_bytes = estimate_zoned_summary_sched_bytes(&scan_config.file_groups);
        let initial_acc_bytes = spec.aggs.len().saturating_mul(size_of::<ScalarAggState>());
        let mut zoned_sched_res =
            FusedReservation::new("FusedScalarAggregateExec[zoned_sched]", &pool);
        let mut summary_res =
            FusedReservation::new("FusedScalarAggregateExec[zoned_summary]", &pool);
        if zoned_sched_res.sync_exact(sched_est_bytes).is_ok()
            && summary_res.sync_exact(initial_acc_bytes).is_ok()
        {
            let coalesced = coalesce_full_file_ranges(&scan_config.file_groups);
            let mut summary_acc = ScalarAggAccumulator::new(&spec.aggs);
            let session = spec.vortex_source.vortex_session().clone();
            let plan_ref = &zoned_plan;
            let spec_ref = spec.as_ref();
            let session_ref = &session;
            let store_ref = &object_store;
            let pool_ref = &pool;
            let cancel_ref = &exec_cancel;

            let mut outcomes = futures_util::stream::iter(coalesced)
                .map(|(group_idx, file)| async move {
                    try_summarize_file(
                        group_idx,
                        file,
                        plan_ref,
                        spec_ref,
                        session_ref,
                        store_ref,
                        pool_ref,
                        cancel_ref,
                    )
                    .await
                })
                .buffer_unordered(worker_budget.max(1));

            let mut fallback_by_group: Vec<Vec<PartitionedFile>> =
                vec![Vec::new(); scan_config.file_groups.len()];
            let mut any_fallback = false;
            let mut retained_mixed_bytes = 0_usize;
            while let Some(res) = outcomes.next().await {
                match res? {
                    FileZonedOutcome::Exact(file_acc, file_res) => {
                        let merge_budget = summary_acc
                            .allocated_bytes()
                            .saturating_add(file_acc.allocated_bytes());
                        summary_res.sync_exact(merge_budget)?;
                        summary_acc.merge_from(&file_acc);
                        drop(file_acc);
                        drop(file_res);
                        summary_res.sync_exact(summary_acc.allocated_bytes())?;
                    }
                    FileZonedOutcome::Partial {
                        acc: file_acc,
                        file_res,
                        mixed_ranges_bytes,
                        group_idx,
                        narrowed_file,
                    } => {
                        let merge_budget = summary_acc
                            .allocated_bytes()
                            .saturating_add(file_acc.allocated_bytes());
                        summary_res.sync_exact(merge_budget)?;
                        summary_acc.merge_from(&file_acc);
                        retained_mixed_bytes =
                            retained_mixed_bytes.saturating_add(mixed_ranges_bytes);
                        zoned_sched_res.sync_exact(
                            zoned_sched_res
                                .reserved()
                                .saturating_add(mixed_ranges_bytes),
                        )?;
                        drop(file_acc);
                        drop(file_res);
                        summary_res.sync_exact(summary_acc.allocated_bytes())?;
                        partial_narrowed_files.push((group_idx, narrowed_file));
                    }
                    FileZonedOutcome::Fallback(group_idx, file) => {
                        fallback_by_group[group_idx].push(file);
                        any_fallback = true;
                    }
                }
            }
            drop(outcomes);

            if !any_fallback && partial_narrowed_files.is_empty() {
                drop(fallback_by_group);
                drop(zoned_sched_res);
                let (batch, output_reservation) =
                    emit_reserved_scalar_batch(&spec, summary_acc.states(), &pool)?;
                drop(summary_acc);
                drop(summary_res);
                return Ok((batch, output_reservation));
            }

            final_acc = Some(summary_acc);
            final_reservation = Some(summary_res);
            has_morsel_files = any_fallback;
            if any_fallback {
                let mut narrowed_config = scan_config.into_owned();
                for (fg, files) in narrowed_config
                    .file_groups
                    .iter_mut()
                    .zip(fallback_by_group)
                {
                    *fg = FileGroup::new(files);
                }
                scan_config = Cow::Owned(narrowed_config);
            }
            retained_mixed_bytes_for_scan = retained_mixed_bytes;
            retained_zoned_sched_res = Some(zoned_sched_res);
        } else {
            drop(summary_res);
            drop(zoned_sched_res);
        }
    } else if scan_config
        .file_groups
        .iter()
        .any(|fg| fg.files().iter().any(|f| f.range.is_some()))
    {
        let coalesce_est = estimate_zoned_summary_sched_bytes(&scan_config.file_groups);
        let mut coalesce_res = FusedReservation::new("FusedScalarAggregateExec[coalesce]", &pool);
        if coalesce_res.sync_exact(coalesce_est).is_ok() {
            let coalesced = coalesce_full_file_ranges(&scan_config.file_groups);
            let mut grouped: Vec<Vec<PartitionedFile>> =
                vec![Vec::new(); scan_config.file_groups.len()];
            for (group_idx, file) in coalesced {
                if let Some(slot) = grouped.get_mut(group_idx) {
                    slot.push(file);
                }
            }
            let mut owned = scan_config.into_owned();
            owned.file_groups = grouped.into_iter().map(FileGroup::new).collect();
            scan_config = Cow::Owned(owned);
            retained_zoned_sched_res = Some(coalesce_res);
        } else {
            drop(coalesce_res);
        }
    }

    let mut scheduler_reservation =
        FusedReservation::new("FusedScalarAggregateExec[scheduler]", &pool);
    let (scheduler, mut seed_claims) = if has_morsel_files {
        let seed_bytes = worker_budget.saturating_mul(size_of::<(usize, RunningClaim)>());
        let has_row_range_access_plan = scan_config.file_groups.iter().any(|fg| {
            fg.files().iter().any(|f| {
                f.extensions
                    .get::<VortexAccessPlan>()
                    .and_then(VortexAccessPlan::row_ranges)
                    .is_some()
            })
        });
        // Coalesce contiguous/overlapping byte `FileRange`s into one scan unit
        // per physical file; preserve explicit `VortexAccessPlan` row ranges
        // (and disconnected byte ranges) verbatim.
        let sched = Arc::new(if has_row_range_access_plan {
            MorselScheduler::try_new_reserved(
                scan_config.as_ref(),
                worker_budget,
                seed_bytes,
                &mut scheduler_reservation,
            )?
        } else {
            MorselScheduler::try_new_per_file_reserved(
                scan_config.as_ref(),
                worker_budget,
                seed_bytes,
                &mut scheduler_reservation,
            )?
        });
        // Collect all bounded seed claims (`W = worker_budget.min(claims)`) BEFORE
        // spawning any worker so fast workers cannot drain seeds and reduce
        // effective parallelism below `W`.
        let mut seeds = Vec::with_capacity(worker_budget);
        for worker_idx in 0..worker_budget {
            let Some(first_claim) = MorselScheduler::claim_for_worker(&sched, worker_idx) else {
                break;
            };
            seeds.push(first_claim);
        }
        (Some(sched), seeds)
    } else {
        (None, Vec::new())
    };
    drop(scan_config);
    // Reverse so `.pop()` visits narrowed files in deterministic original order.
    partial_narrowed_files.reverse();
    partial_narrowed_files.shrink_to_fit();
    if let Some(res) = retained_zoned_sched_res.as_mut() {
        let retained_narrowed_bytes =
            retained_mixed_bytes_for_scan.saturating_add(estimate_owned_narrowed_files_bytes(
                &partial_narrowed_files,
                partial_narrowed_files.capacity(),
            ));
        let _ = res.sync_exact(retained_narrowed_bytes);
    }
    let total_workers = worker_budget
        .min(partial_narrowed_files.len())
        .max(seed_claims.len());

    let shared = Arc::new(ScalarWorkerShared {
        spec: Arc::clone(&spec),
        object_store,
        narrowed_files: Mutex::new(partial_narrowed_files),
        scheduler,
        cancel: exec_cancel.clone(),
        work_diag,
        substrate,
        pool: Arc::clone(&pool),
    });

    seed_claims.reverse();
    let mut join_set = tokio::task::JoinSet::new();
    for worker_idx in 0..total_workers {
        let first_claim = seed_claims.pop();
        join_set.spawn(run_scalar_worker(
            worker_idx,
            first_claim,
            Arc::clone(&shared),
        ));
    }

    loop {
        let next_joined = tokio::select! {
            biased;
            () = exec_cancel.cancelled() => {
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            joined = join_set.join_next() => joined,
        };
        let Some(joined) = next_joined else {
            break;
        };
        let (partial, partial_reservation) = match joined {
            Ok(Ok(res)) => res,
            Ok(Err(err)) => {
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "FusedScalarAggregateExec worker join error: {join_err}"
                )));
            }
        };

        if let (Some(dst), Some(dst_res)) = (final_acc.as_mut(), final_reservation.as_mut()) {
            let merge_budget = dst
                .allocated_bytes()
                .saturating_add(partial.allocated_bytes());
            if let Err(err) = dst_res.sync_exact(merge_budget) {
                drop(partial);
                drop(partial_reservation);
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(err);
            }
            dst.merge_from(&partial);
            drop(partial);
            drop(partial_reservation);
            if let Err(err) = dst_res.sync_exact(dst.allocated_bytes()) {
                abort_and_drain(&exec_cancel, &mut join_set).await;
                return Err(err);
            }
        } else {
            final_acc = Some(partial);
            final_reservation = Some(partial_reservation);
        }
    }

    drop(shared);
    drop(scheduler_reservation);
    drop(retained_zoned_sched_res);

    if let Some(acc) = final_acc {
        let (batch, output_reservation) = emit_reserved_scalar_batch(&spec, acc.states(), &pool)?;
        drop(acc);
        drop(final_reservation);
        Ok((batch, output_reservation))
    } else {
        emit_empty_scalar_batch(&spec, &pool)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use arrow::array::{Float64Array, Int8Array, Int64Array, StringArray, UInt64Array};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use arrow::record_batch::RecordBatch;
    use bytes::Bytes;
    use datafusion::datasource::listing::PartitionedFile;
    use datafusion::datasource::object_store::ObjectStoreUrl;
    use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
    use datafusion::execution::TaskContext;
    use datafusion::execution::memory_pool::{
        GreedyMemoryPool, MemoryConsumer, MemoryLimit, MemoryPool, MemoryReservation,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::physical_plan::{ExecutionPlan, collect};
    use datafusion::prelude::SessionConfig;
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::{ObjectStore, ObjectStoreExt as _};
    use tokio::sync::Notify;
    use vortex_datafusion::{VortexSource, VortexTableOptions};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::vala::api::QueryClass;

    use super::*;
    use crate::oracle::bindings::{OracleExecutionGrant, bind_test_session};
    use crate::oracle::fused::spec::ScalarAggKind;
    use crate::oracle::vortex_scan::oracle_vortex_session;
    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    /// Test [`MemoryPool`] wrapper that records worker shrink events and any
    /// post-shrink regrow events to verify high-water headroom retention (zero
    /// intermediate shrink/reacquire across repeated `> 1 MiB` spans).
    #[derive(Debug)]
    struct ShrinkTrackingPool {
        inner: GreedyMemoryPool,
        peak_reserved: AtomicUsize,
        worker_shrinks: AtomicUsize,
        worker_grows_after_shrink: AtomicUsize,
    }

    impl ShrinkTrackingPool {
        /// Creates a new tracking pool capped at `limit` bytes.
        fn new(limit: usize) -> Self {
            Self {
                inner: GreedyMemoryPool::new(limit),
                peak_reserved: AtomicUsize::new(0),
                worker_shrinks: AtomicUsize::new(0),
                worker_grows_after_shrink: AtomicUsize::new(0),
            }
        }

        /// Returns the peak reserved bytes observed across this pool's lifetime.
        fn peak_reserved(&self) -> usize {
            self.peak_reserved.load(Ordering::SeqCst)
        }

        /// Returns the number of nonzero shrink calls issued by scalar workers.
        fn worker_shrinks(&self) -> usize {
            self.worker_shrinks.load(Ordering::SeqCst)
        }

        /// Returns the number of worker growth calls that occurred after any
        /// worker shrink (must be `0` when high-water headroom is retained
        /// until teardown).
        fn worker_grows_after_shrink(&self) -> usize {
            self.worker_grows_after_shrink.load(Ordering::SeqCst)
        }
    }

    impl fmt::Display for ShrinkTrackingPool {
        fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
            write!(f, "ShrinkTrackingPool({})", self.inner)
        }
    }

    impl MemoryPool for ShrinkTrackingPool {
        fn name(&self) -> &str {
            self.inner.name()
        }

        fn register(&self, consumer: &MemoryConsumer) {
            self.inner.register(consumer);
        }

        fn unregister(&self, consumer: &MemoryConsumer) {
            self.inner.unregister(consumer);
        }

        fn grow(&self, reservation: &MemoryReservation, additional: usize) {
            self.inner.grow(reservation, additional);
            self.peak_reserved
                .fetch_max(self.inner.reserved(), Ordering::SeqCst);
        }

        fn shrink(&self, reservation: &MemoryReservation, shrink: usize) {
            if shrink > 0
                && reservation
                    .consumer()
                    .name()
                    .starts_with("FusedScalarAggregateExec[worker:")
            {
                self.worker_shrinks.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.shrink(reservation, shrink);
        }

        fn try_grow(
            &self,
            reservation: &MemoryReservation,
            additional: usize,
        ) -> DataFusionResult<()> {
            if additional > 0
                && reservation
                    .consumer()
                    .name()
                    .starts_with("FusedScalarAggregateExec[worker:")
                && self.worker_shrinks.load(Ordering::SeqCst) > 0
            {
                self.worker_grows_after_shrink
                    .fetch_add(1, Ordering::SeqCst);
            }
            self.inner.try_grow(reservation, additional)?;
            self.peak_reserved
                .fetch_max(self.inner.reserved(), Ordering::SeqCst);
            Ok(())
        }

        fn reserved(&self) -> usize {
            self.inner.reserved()
        }

        fn memory_limit(&self) -> MemoryLimit {
            self.inner.memory_limit()
        }
    }

    use crate::oracle::fused::test_support::ControlledObjectStore;

    /// Writes a compact Vortex file containing `count` rows of `(wyrd_ingested_at, val: Int8)`
    /// encoded via FastLanes (eligible for [`vortex::encodings::fastlanes::PreparedPrimitive`])
    /// and returns `(raw_bytes, sum, min, max)`.
    ///
    /// # Panics
    ///
    /// Panics if the test fixture batch or Vortex writer fails.
    fn make_test_vortex_bytes(
        tenant: DataTenantId,
        schema: &Arc<Schema>,
        base_val: i8,
        count: usize,
    ) -> (Bytes, i64, i8, i8) {
        let ts: Vec<i64> = (0..count)
            .map(|i| 1_700_000_000_000_000 + i64::try_from(i).expect("index fits i64"))
            .collect();
        let vals: Vec<i8> = (0..count)
            .map(|i| base_val + i8::try_from(i % 24).expect("fits i8"))
            .collect();
        let sum: i64 = vals.iter().map(|&v| i64::from(v)).sum();
        let min_v = vals.iter().copied().min().unwrap_or(i8::MAX);
        let max_v = vals.iter().copied().max().unwrap_or(i8::MIN);
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(arrow::array::TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
                Arc::new(Int8Array::from(vals)),
            ],
        )
        .expect("build batch");
        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            schema,
            "scalar-exec-unit",
            VortexWriterOptions {
                time_column: Some("wyrd_ingested_at"),
                two_layer_compact: true,
                ..VortexWriterOptions::default()
            },
        )
        .expect("open writer");
        writer.write(&batch).expect("write batch");
        let (_, _, raw) = writer.finish(tenant, None).expect("finish writer");
        (Bytes::from(raw), sum, min_v, max_v)
    }

    /// Constructs a [`FusedScalarAggregateExec`] computing `COUNT(*)`, `SUM(val)`,
    /// `AVG(val)`, `MIN(val)`, and `MAX(val)` over `file_groups` in `output_mode`.
    ///
    /// # Panics
    ///
    /// Panics if the static test object-store URL fails to parse.
    fn build_scalar_exec(
        table_schema: Arc<Schema>,
        file_groups: Vec<FileGroup>,
        output_mode: AggregateOutputMode,
    ) -> Arc<FusedScalarAggregateExec> {
        let mut options = VortexTableOptions::default();
        options.scan_v2 = true;
        let vortex_source = Arc::new(
            VortexSource::new(Arc::clone(&table_schema).into(), oracle_vortex_session())
                .with_options(options)
                .with_projection_pushdown(true),
        );
        let file_scan_config = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://scalar-test").expect("parse url"),
            Arc::clone(&vortex_source)
                as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(file_groups)
        .build();

        let aggs = vec![
            ScalarAggKind::CountStar,
            ScalarAggKind::Sum {
                col_idx: 0,
                input_type: DataType::Int8,
                output_type: DataType::Int64,
                input_nullable: false,
            },
            ScalarAggKind::Avg {
                col_idx: 0,
                input_type: DataType::Int8,
                input_nullable: false,
            },
            ScalarAggKind::Min {
                col_idx: 0,
                data_type: DataType::Int8,
                input_nullable: false,
            },
            ScalarAggKind::Max {
                col_idx: 0,
                data_type: DataType::Int8,
                input_nullable: false,
            },
        ];
        let output_schema = match output_mode {
            AggregateOutputMode::Partial => Arc::new(Schema::new(vec![
                Field::new("count_star", DataType::Int64, false),
                Field::new("sum", DataType::Int64, true),
                Field::new("avg_count", DataType::UInt64, true),
                Field::new("avg_sum", DataType::Float64, true),
                Field::new("min", DataType::Int8, true),
                Field::new("max", DataType::Int8, true),
            ])),
            AggregateOutputMode::Single | AggregateOutputMode::Final => {
                Arc::new(Schema::new(vec![
                    Field::new("count_star", DataType::Int64, false),
                    Field::new("sum", DataType::Int64, true),
                    Field::new("avg", DataType::Float64, true),
                    Field::new("min", DataType::Int8, true),
                    Field::new("max", DataType::Int8, true),
                ]))
            }
        };
        // Tests built via `build_scalar_exec` exercise the parallel tile-decode
        // worker path (overlap barriers, `prepared_tiles_consumed`, worker
        // scratch reservations, and sibling abort/drop). Mark `has_filter: true`
        // so they bypass the unfiltered `Zoned` summary fast path; dedicated
        // `Zoned` summary tests cover `has_filter: false` and `WHERE col <> 0`.
        Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            vortex_source,
            file_scan_config,
            needed_scan_cols: vec![1],
            col_to_aggs: vec![vec![1, 2, 3, 4]],
            aggs,
            output_schema,
            output_mode,
            has_filter: true,
        }))
    }

    /// Verifies that `scoped_file_scan_config` restricts `Partial` mode to the
    /// requested file group while preserving original `group_idx` values for
    /// [`MorselScheduler`].
    ///
    /// # Panics
    ///
    /// Panics if morsel counts or `group_idx` assignments deviate from expected.
    #[test]
    fn scoped_file_scan_config_restricts_morsels_to_partial_partition_and_preserves_group_idx() {
        let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            oracle_vortex_session(),
        ));
        let cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://morsel-scope").expect("parse url"),
            source as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![
            FileGroup::new(vec![PartitionedFile::new("g0_small.vortex", 16 * 1024)]),
            FileGroup::new(vec![PartitionedFile::new(
                "g1_large.vortex",
                32 * 1024 * 1024,
            )]),
        ])
        .build();

        // Partition 0 has 1 small file -> MorselScheduler produces 1 morsel with group_idx=0.
        let p0 = scoped_file_scan_config(&cfg, Some(0));
        let sched0 = MorselScheduler::new(p0.as_ref(), 8);
        let m0 = sched0.next_for_worker(0).expect("one morsel in p0");
        assert_eq!(m0.group_idx, 0);
        assert!(sched0.next_for_worker(1).is_none());

        // Partition 1 has a 32 MiB file -> MorselScheduler splits into 8 morsels, all group_idx=1.
        let p1 = scoped_file_scan_config(&cfg, Some(1));
        let sched1 = MorselScheduler::new(p1.as_ref(), 8);
        let mut p1_morsels = 0_usize;
        for w in 0..8 {
            while let Some(m) = sched1.next_for_worker(w) {
                assert_eq!(m.group_idx, 1);
                p1_morsels += 1;
            }
        }
        assert_eq!(p1_morsels, 8);
    }

    /// Proves Class B (width invariance across `W = 1, 2, 4` and deterministic
    /// live worker overlap via a 2-worker barrier in both `Single` and `Partial`
    /// modes, checking all `Partial` state columns), Class C
    /// (`prepared_tiles_consumed > 0 && generic_decode_spans == 0`), and Class D
    /// (tight `MemoryPool` pre-admission refusal and zero settlement).
    ///
    /// # Panics
    ///
    /// Panics if any aggregate column, concurrency barrier, work counter, or
    /// memory-pool invariant fails.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_multi_morsel_single_and_partial_modes_preserve_exact_parity() {
        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("val", DataType::Int8, false),
        ]));
        let backing = Arc::new(InMemory::new());

        // 4 files across 2 file groups (2 files per group), 2,500 rows each = 10,000 rows total.
        let mut group0_files = Vec::new();
        let mut group1_files = Vec::new();
        let mut expected_total_sum = 0_i64;
        let mut expected_g1_sum = 0_i64;
        let mut expected_min = i8::MAX;
        let mut expected_max = i8::MIN;
        let mut expected_g1_min = i8::MAX;
        let mut expected_g1_max = i8::MIN;
        for idx in 0..4_usize {
            let base = i8::try_from(idx * 25 + 1).expect("fits i8");
            let (raw, file_sum, file_min, file_max) =
                make_test_vortex_bytes(tenant, &schema, base, 2_500);
            let path = format!("tenant/f{idx}.vortex");
            backing
                .put(&ObjectPath::from(path.as_str()), raw.clone().into())
                .await
                .expect("put file");
            let pf = PartitionedFile::new(path, raw.len() as u64);
            expected_total_sum += file_sum;
            expected_min = expected_min.min(file_min);
            expected_max = expected_max.max(file_max);
            if idx < 2 {
                group0_files.push(pf);
            } else {
                expected_g1_sum += file_sum;
                expected_g1_min = expected_g1_min.min(file_min);
                expected_g1_max = expected_g1_max.max(file_max);
                group1_files.push(pf);
            }
        }

        for width in [1_usize, 2, 4] {
            let store = Arc::new(ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&backing) as Arc<dyn ObjectStore>,
                width,
            ));
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let runtime_env = Arc::new(
                RuntimeEnvBuilder::new()
                    .with_memory_pool(Arc::clone(&pool))
                    .build()
                    .expect("runtime env"),
            );
            runtime_env.register_object_store(
                ObjectStoreUrl::parse("memory://scalar-test")
                    .expect("url")
                    .as_ref(),
                Arc::clone(&store) as Arc<dyn ObjectStore>,
            );
            let task_ctx = Arc::new(
                TaskContext::default()
                    .with_session_config(SessionConfig::new().with_target_partitions(width))
                    .with_runtime(Arc::clone(&runtime_env)),
            );

            let exec_single = build_scalar_exec(
                Arc::clone(&schema),
                vec![
                    FileGroup::new(group0_files.clone()),
                    FileGroup::new(group1_files.clone()),
                ],
                AggregateOutputMode::Single,
            );
            let batches = collect(
                Arc::clone(&exec_single) as Arc<dyn ExecutionPlan>,
                Arc::clone(&task_ctx),
            )
            .await
            .expect("single mode collect");
            assert_eq!(batches.len(), 1);
            let b = &batches[0];
            assert_eq!(
                b.column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("count")
                    .value(0),
                10_000
            );
            assert_eq!(
                b.column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("sum")
                    .value(0),
                expected_total_sum
            );
            let avg = b
                .column(2)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("avg")
                .value(0);
            assert!((avg - (expected_total_sum as f64 / 10_000.0)).abs() < 1e-9);
            assert_eq!(
                b.column(3)
                    .as_any()
                    .downcast_ref::<Int8Array>()
                    .expect("min")
                    .value(0),
                expected_min
            );
            assert_eq!(
                b.column(4)
                    .as_any()
                    .downcast_ref::<Int8Array>()
                    .expect("max")
                    .value(0),
                expected_max
            );

            let metrics = exec_single.metrics().expect("metrics");
            let prepared_tiles = metrics
                .sum_by_name(PREPARED_TILES_CONSUMED_METRIC)
                .map_or(0, |v| v.as_usize());
            let generic_spans = metrics
                .sum_by_name(GENERIC_DECODE_SPANS_METRIC)
                .map_or(0, |v| v.as_usize());
            assert!(
                prepared_tiles > 0,
                "width={width}: expected prepared_tiles_consumed > 0, got {prepared_tiles}"
            );
            assert_eq!(
                generic_spans, 0,
                "width={width}: expected generic_decode_spans == 0, got {generic_spans}"
            );
            if width >= 2 {
                assert!(
                    store.peak_active() >= 2,
                    "width={width}: expected >= 2 overlapping active worker reads, got {}",
                    store.peak_active()
                );
            }
            assert_eq!(pool.reserved(), 0, "width={width}: pool must settle to 0");
        }

        // Partial mode restricted to partition 1 (2 files) with 2-worker overlap barrier
        // and full verification of all 6 Partial intermediate state columns.
        let partial_store = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&backing) as Arc<dyn ObjectStore>,
            2,
        ));
        let partial_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let partial_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&partial_pool))
                .build()
                .expect("runtime env"),
        );
        partial_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&partial_store) as Arc<dyn ObjectStore>,
        );
        let partial_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(4))
                .with_runtime(partial_env),
        );
        let exec_partial = build_scalar_exec(
            Arc::clone(&schema),
            vec![
                FileGroup::new(group0_files.clone()),
                FileGroup::new(group1_files.clone()),
            ],
            AggregateOutputMode::Partial,
        );
        let mut p1_stream = exec_partial
            .execute(1, partial_ctx)
            .expect("execute partition 1");
        let p1_batch = p1_stream
            .next()
            .await
            .expect("partition 1 batch")
            .expect("partition 1 ok");
        assert!(
            partial_store.peak_active() >= 2,
            "Partial mode with 2 files must overlap >= 2 workers, got {}",
            partial_store.peak_active()
        );
        assert_eq!(
            p1_batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("partial count")
                .value(0),
            5_000
        );
        assert_eq!(
            p1_batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("partial sum")
                .value(0),
            expected_g1_sum
        );
        assert_eq!(
            p1_batch
                .column(2)
                .as_any()
                .downcast_ref::<UInt64Array>()
                .expect("partial avg_count")
                .value(0),
            5_000
        );
        let p1_avg_sum = p1_batch
            .column(3)
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("partial avg_sum")
            .value(0);
        assert!((p1_avg_sum - expected_g1_sum as f64).abs() < 1e-9);
        assert_eq!(
            p1_batch
                .column(4)
                .as_any()
                .downcast_ref::<Int8Array>()
                .expect("partial min")
                .value(0),
            expected_g1_min
        );
        assert_eq!(
            p1_batch
                .column(5)
                .as_any()
                .downcast_ref::<Int8Array>()
                .expect("partial max")
                .value(0),
            expected_g1_max
        );
        assert_eq!(
            partial_pool.reserved(),
            p1_batch.get_array_memory_size(),
            "output batch reservation must remain retained while partial stream is live"
        );
        assert!(
            p1_stream.next().await.is_none(),
            "partial scalar stream must complete after single row"
        );
        assert_eq!(
            partial_pool.reserved(),
            0,
            "pool must settle to 0 after partial stream completion"
        );

        // Class D: tight MemoryPool refuses before scratch allocation and settles to 0.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024));
        let tight_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&tight_pool))
                .build()
                .expect("tight runtime env"),
        );
        tight_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            backing as Arc<dyn ObjectStore>,
        );
        let tight_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(4))
                .with_runtime(tight_env),
        );
        let exec_tight = build_scalar_exec(
            schema,
            vec![FileGroup::new(group0_files), FileGroup::new(group1_files)],
            AggregateOutputMode::Single,
        );
        let err = collect(exec_tight as Arc<dyn ExecutionPlan>, tight_ctx)
            .await
            .expect_err("tight pool must refuse before allocation");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(tight_pool.reserved(), 0, "tight pool must settle to 0");
    }

    /// Proves Class D high-water headroom retention across repeated `> 1 MiB`
    /// fallback spans on a single worker: zero intermediate shrink/reacquire
    /// occurs between spans, leaving only the single teardown shrink when the
    /// worker drops scratch.
    ///
    /// # Panics
    ///
    /// Panics if more than one worker shrink occurs or if the pool does not
    /// settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_spans_retain_high_water_headroom_without_intermediate_shrinks() {
        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let tenant = DataTenantId::new_v7();
        let str_schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("s", DataType::Utf8, false),
        ]));
        let store = Arc::new(InMemory::new());
        let mut files = Vec::new();
        // Four files each decoding a > 1.5 MiB Arrow string span (above 1 MiB MEMORY_SYNC_GRANULARITY).
        let payload = "x".repeat(4 * 1024);
        for idx in 0..4_usize {
            let n = 400_usize;
            let ts: Vec<i64> = (0..n)
                .map(|i| {
                    1_700_000_000_000_000 + i64::try_from(idx * n + i).expect("index fits i64")
                })
                .collect();
            let strings: Vec<String> = (0..n).map(|i| format!("{idx}_{i:04}_{payload}")).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&str_schema),
                vec![
                    Arc::new(
                        arrow::array::TimestampMicrosecondArray::from(ts).with_timezone("UTC"),
                    ),
                    Arc::new(StringArray::from(strings)),
                ],
            )
            .expect("build string batch");
            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                &str_schema,
                "scalar-headroom-test",
                VortexWriterOptions {
                    time_column: Some("wyrd_ingested_at"),
                    two_layer_compact: false,
                    ..VortexWriterOptions::default()
                },
            )
            .expect("open writer");
            writer.write(&batch).expect("write batch");
            let (_, _, raw) = writer.finish(tenant, None).expect("finish writer");
            let path = format!("tenant/large_{idx}.vortex");
            store
                .put(
                    &ObjectPath::from(path.as_str()),
                    Bytes::from(raw.clone()).into(),
                )
                .await
                .expect("put file");
            files.push(PartitionedFile::new(path, raw.len() as u64));
        }

        let mut options = VortexTableOptions::default();
        options.scan_v2 = true;
        let vortex_source = Arc::new(
            VortexSource::new(Arc::clone(&str_schema).into(), oracle_vortex_session())
                .with_options(options)
                .with_projection_pushdown(true),
        );
        let file_scan_config = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://scalar-test").expect("parse url"),
            Arc::clone(&vortex_source)
                as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(files)])
        .build();
        let exec = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            vortex_source,
            file_scan_config,
            needed_scan_cols: vec![1],
            col_to_aggs: vec![vec![0, 1]],
            aggs: vec![
                ScalarAggKind::MinBytes {
                    col_idx: 0,
                    data_type: DataType::Utf8,
                },
                ScalarAggKind::MaxBytes {
                    col_idx: 0,
                    data_type: DataType::Utf8,
                },
            ],
            output_schema: Arc::new(Schema::new(vec![
                Field::new("min_s", DataType::Utf8, true),
                Field::new("max_s", DataType::Utf8, true),
            ])),
            output_mode: AggregateOutputMode::Single,
            has_filter: false,
        }));

        let tracking_pool = Arc::new(ShrinkTrackingPool::new(64 * 1024 * 1024));
        let pool: Arc<dyn MemoryPool> = Arc::clone(&tracking_pool) as Arc<dyn MemoryPool>;
        let runtime_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("runtime env"),
        );
        runtime_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            store,
        );
        let task_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(1))
                .with_runtime(runtime_env),
        );

        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
            .await
            .expect("collect large spans");
        assert_eq!(batches.len(), 1);
        let metrics = exec.metrics().expect("metrics");
        let generic_spans = metrics
            .sum_by_name(GENERIC_DECODE_SPANS_METRIC)
            .map_or(0, |v| v.as_usize());
        assert_eq!(
            generic_spans, 4,
            "expected all 4 >1.5 MiB fallback spans to be consumed, got {generic_spans}"
        );
        assert!(
            tracking_pool.peak_reserved() > 1_500_000,
            "expected actual consumed fallback spans to exceed 1.5 MiB, got peak={} B",
            tracking_pool.peak_reserved()
        );
        assert_eq!(
            tracking_pool.worker_grows_after_shrink(),
            0,
            "worker must never shrink and reacquire headroom across repeated >1 MiB spans"
        );
        // Exactly 2 shrinks total on teardown: `sync_exact(acc.allocated_bytes())`
        // at worker exit + `MemoryReservation::drop` after emission (zero during scan).
        assert_eq!(
            tracking_pool.worker_shrinks(),
            2,
            "expected only teardown + drop shrinks across 4 repeated >1 MiB spans, got {}",
            tracking_pool.worker_shrinks()
        );
        assert_eq!(pool.reserved(), 0, "pool must settle to 0");
    }

    /// Proves in-flight coordinator cancellation and sibling-error abort-and-drain:
    ///
    /// 1. Holds two live workers with charged `FusedReservation`s inside active
    ///    reads, cancels through `FusedScalarAggregateExec::execute`'s bound
    ///    `CancellationToken`, and asserts terminal cancellation + immediate
    ///    `0`-byte settlement.
    /// 2. Injects a failure in one worker while a sibling worker is live with
    ///    charged memory, and asserts the coordinator aborts and drains the
    ///    sibling so memory settles to `0` before returning the error.
    ///
    /// # Panics
    ///
    /// Panics if workers fail to overlap with live charges, if cancellation or
    /// error propagation does not fire, or if memory does not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn coordinator_cancels_and_aborts_live_workers_with_zero_settlement() {
        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("val", DataType::Int8, false),
        ]));
        let backing = Arc::new(InMemory::new());
        let (raw0, _, _, _) = make_test_vortex_bytes(tenant, &schema, 1, 1_024);
        let (raw1, _, _, _) = make_test_vortex_bytes(tenant, &schema, 30, 1_024);
        let p0 = "tenant/live_0.vortex";
        let p1 = "tenant/live_1.vortex";
        backing
            .put(&ObjectPath::from(p0), raw0.clone().into())
            .await
            .expect("put p0");
        backing
            .put(&ObjectPath::from(p1), raw1.clone().into())
            .await
            .expect("put p1");
        let files = vec![FileGroup::new(vec![
            PartitionedFile::new(p0, raw0.len() as u64),
            PartitionedFile::new(p1, raw1.len() as u64),
        ])];

        // 1. In-flight coordinator cancellation with >= 2 live workers holding charged memory.
        let two_active = Arc::new(Notify::new());
        let (_release_tx, release_rx) = tokio::sync::watch::channel(false);
        let hold_store = Arc::new(
            ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&backing) as Arc<dyn ObjectStore>,
                1,
            )
            .with_park_gate(2, Arc::clone(&two_active), release_rx),
        );
        let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        let cancel_token = grant.cancellation.clone();
        let cancel_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&cancel_pool),
            grant,
        );
        cancel_ctx.runtime_env().register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&hold_store) as Arc<dyn ObjectStore>,
        );
        let exec_cancel = build_scalar_exec(
            Arc::clone(&schema),
            files.clone(),
            AggregateOutputMode::Single,
        );

        let notified = two_active.notified();
        let handle = tokio::spawn(collect(exec_cancel as Arc<dyn ExecutionPlan>, cancel_ctx));
        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .expect("two workers must become live");
        assert!(
            cancel_pool.reserved() > 0,
            "live workers must hold nonzero governed memory before cancel"
        );
        cancel_token.cancel();

        let err = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("cancelled query must terminate promptly")
            .expect("join handle ok")
            .expect_err("cancelled query must return error");
        assert!(
            err.to_string().contains("query cancelled"),
            "unexpected cancellation error: {err}"
        );
        assert_eq!(
            cancel_pool.reserved(),
            0,
            "coordinator cancel must settle all worker reservations to 0"
        );

        // 2. Sibling-error abort-and-drain: p0 fails while p1 is live with charged memory.
        let (_fail_release_tx, fail_release_rx) = tokio::sync::watch::channel(false);
        let fail_store = Arc::new(
            ControlledObjectStore::with_overlap_barrier(backing as Arc<dyn ObjectStore>, 2)
                .with_fail_on_path(p0.to_owned())
                .with_park_gate(2, Arc::new(Notify::new()), fail_release_rx),
        );
        let err_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let err_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&err_pool))
                .build()
                .expect("err runtime env"),
        );
        err_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&fail_store) as Arc<dyn ObjectStore>,
        );
        let err_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(err_env),
        );
        let exec_err = build_scalar_exec(schema, files, AggregateOutputMode::Single);
        let err = tokio::time::timeout(
            Duration::from_secs(5),
            collect(exec_err as Arc<dyn ExecutionPlan>, err_ctx),
        )
        .await
        .expect("sibling-error query must terminate promptly")
        .expect_err("injected worker failure must fail query");
        assert!(
            err.to_string().contains("injected worker read failure"),
            "unexpected error: {err}"
        );
        assert!(
            fail_store.peak_active() >= 2,
            "sibling worker must have been live concurrently"
        );
        assert_eq!(
            err_pool.reserved(),
            0,
            "abort-and-drain must settle live sibling reservation to 0"
        );
    }

    /// Verifies that `Partial` mode shares one execution-wide worker budget
    /// (`target_partitions`) across partitions rather than multiplying `P x W`,
    /// and that empty-input execution pre-admits accumulator bytes before
    /// constructing `ScalarAggAccumulator`.
    ///
    /// # Panics
    ///
    /// Panics if concurrent active reads exceed `target_partitions` or if
    /// empty-input pre-admission fails to refuse under a 1-byte pool.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn partial_mode_shares_worker_budget_and_empty_input_pre_admits() {
        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("val", DataType::Int8, false),
        ]));
        let backing = Arc::new(InMemory::new());

        // 4 file groups (4 Partial partitions), 2 files per group, target_partitions = 2.
        // Without a shared budget, 4 partitions x 2 workers = 8 concurrent workers.
        // With the shared execution-wide semaphore, peak active must stay <= 2.
        let mut groups = Vec::new();
        for g in 0..4_usize {
            let mut g_files = Vec::new();
            for f in 0..2_usize {
                let (raw, _, _, _) = make_test_vortex_bytes(tenant, &schema, 1, 512);
                let path = format!("tenant/budget_g{g}_f{f}.vortex");
                backing
                    .put(&ObjectPath::from(path.as_str()), raw.clone().into())
                    .await
                    .expect("put file");
                g_files.push(PartitionedFile::new(path, raw.len() as u64));
            }
            groups.push(FileGroup::new(g_files));
        }

        let store = Arc::new(ControlledObjectStore::with_overlap_barrier(
            Arc::clone(&backing) as Arc<dyn ObjectStore>,
            1,
        ));
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let runtime_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("runtime env"),
        );
        runtime_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let task_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(runtime_env),
        );
        let exec = build_scalar_exec(Arc::clone(&schema), groups, AggregateOutputMode::Partial);
        let batches = collect(exec as Arc<dyn ExecutionPlan>, task_ctx)
            .await
            .expect("partial collect");
        assert_eq!(batches.len(), 4);
        assert!(
            store.peak_active() <= 2,
            "Partial mode must not exceed target_partitions=2 concurrent workers, observed peak_active={}",
            store.peak_active()
        );
        assert_eq!(pool.reserved(), 0);

        // Empty-input pre-admission must refuse before constructing ScalarAggAccumulator
        // under a 1-byte pool and settle to 0.
        let tiny_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1));
        let tiny_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&tiny_pool))
                .build()
                .expect("tiny runtime env"),
        );
        let tiny_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(1))
                .with_runtime(tiny_env),
        );
        let empty_exec = build_scalar_exec(schema, vec![], AggregateOutputMode::Single);
        let err = collect(empty_exec as Arc<dyn ExecutionPlan>, tiny_ctx)
            .await
            .expect_err("1-byte pool must refuse empty-input accumulator pre-admission");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err:?}"
        );
        assert_eq!(tiny_pool.reserved(), 0);
    }

    /// Proves through the real [`FusedScalarAggregateExec`] production path
    /// that uncompressed host-resident nullable `Primitive` `Int64` Vortex
    /// files never allocate `PrimitiveTileScratch<i64>` (`19,456` B): worker
    /// peak memory on [`crate::oracle::fused::test_support::PeakTrackingPool`]
    /// stays strictly below `size_of::<PrimitiveTileScratch<i64>>()`, settles
    /// to `0`, reports `prepared_tiles_consumed >= 2` with
    /// `generic_decode_spans == 0`, and produces exact `COUNT`/`SUM`/`MIN`/
    /// `MAX` plus bit-exact `AVG` (`to_bits()`) on a rounding- and
    /// cancellation-sensitive (`+/-2^54`) mixed-validity fixture.
    ///
    /// # Panics
    ///
    /// Panics if tile scratch is eagerly allocated, metrics deviate, or any
    /// aggregate disagrees with expected values.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn production_scalar_exec_uncompressed_primitive_avoids_tile_scratch_allocation() {
        use arrow::array::Float64Array as ArrowFloat64Array;
        use vortex::array::IntoArray as _;
        use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, PrimitiveTileScratch};
        use vortex::file::{WriteOptionsSessionExt as _, WriteStrategyBuilder};

        use crate::oracle::fused::test_support::PeakTrackingPool;

        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let schema = Arc::new(Schema::new(vec![Field::new("val", DataType::Int64, true)]));

        // Build a 1,500-row uncompressed Vortex file containing a nullable
        // host-resident `Primitive` Int64 column (crossing 2 1,024-row tiles)
        // with alternating +/-2^54 cancellation pairs and mixed nulls so both
        // the zero-copy borrowed-slice path and 64-bit word popcount/CTZ
        // kernels are exercised end-to-end with bit-exact AVG parity.
        let big = 1_i64 << 54;
        let opts: Vec<Option<i64>> = (0..1_500_usize)
            .map(|i| {
                let valid = !(i / 4).is_multiple_of(5);
                valid.then(|| {
                    let sign = if (i / 4).is_multiple_of(2) { 1 } else { -1 };
                    match i % 4 {
                        0 => sign * big,
                        1 => i64::try_from(i * 3 + 1).expect("fits"),
                        2 => -sign * big,
                        _ => -i64::try_from(i % 7).expect("fits") + 2,
                    }
                })
            })
            .collect();
        let expected_cnt = i64::try_from(opts.iter().flatten().count()).expect("fits");
        let expected_sum: i64 = opts
            .iter()
            .flatten()
            .copied()
            .fold(0_i64, i64::wrapping_add);
        let expected_min = opts.iter().flatten().copied().min().expect("non-empty");
        let expected_max = opts.iter().flatten().copied().max().expect("non-empty");
        let expected_fp_sum: f64 = opts
            .chunks(FL_CHUNK_SIZE)
            .map(|chunk| {
                arrow::compute::sum(&ArrowFloat64Array::from(
                    chunk
                        .iter()
                        .map(|opt| opt.map(|v| v as f64))
                        .collect::<Vec<_>>(),
                ))
                .unwrap_or(0.0)
            })
            .sum();
        let expected_avg = expected_fp_sum / (expected_cnt as f64);

        let prim = vortex::array::arrays::PrimitiveArray::from_option_iter(opts.iter().copied());
        let struct_arr = vortex::array::arrays::StructArray::try_new(
            vortex::dtype::FieldNames::from(["val"]),
            vec![prim.into_array()],
            opts.len(),
            vortex::array::validity::Validity::NonNullable,
        )
        .expect("struct array");
        let vx_session = oracle_vortex_session();
        let strategy = WriteStrategyBuilder::from_session(&vx_session)
            .with_btrblocks_builder(vortex::compressor::BtrBlocksCompressorBuilder::empty())
            .build();
        let mut raw = Vec::new();
        vx_session
            .write_options()
            .with_strategy(strategy)
            .write(&mut raw, struct_arr.into_array().to_array_stream())
            .await
            .expect("write uncompressed primitive vortex file");

        let backing = Arc::new(InMemory::new());
        let path = "tenant/uncompressed_i64.vortex";
        backing
            .put(&ObjectPath::from(path), raw.clone().into())
            .await
            .expect("put file");

        let inner_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let pool = Arc::new(PeakTrackingPool::new(inner_pool));
        let pool_dyn: Arc<dyn MemoryPool> = pool.clone();
        let runtime_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool_dyn))
                .build()
                .expect("runtime env"),
        );
        runtime_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            backing as Arc<dyn ObjectStore>,
        );
        let task_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(1))
                .with_runtime(runtime_env),
        );

        let aggs = vec![
            ScalarAggKind::Count {
                col_idx: 0,
                input_type: DataType::Int64,
            },
            ScalarAggKind::Sum {
                col_idx: 0,
                input_type: DataType::Int64,
                output_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Avg {
                col_idx: 0,
                input_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Min {
                col_idx: 0,
                data_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Max {
                col_idx: 0,
                data_type: DataType::Int64,
                input_nullable: true,
            },
        ];
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("cnt", DataType::Int64, false),
            Field::new("sum_v", DataType::Int64, true),
            Field::new("avg_v", DataType::Float64, true),
            Field::new("min_v", DataType::Int64, true),
            Field::new("max_v", DataType::Int64, true),
        ]));
        let vortex_source = Arc::new(
            VortexSource::new(Arc::clone(&schema).into(), oracle_vortex_session())
                .with_options(VortexTableOptions::default()),
        );
        let file_scan_config = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://scalar-test").expect("url"),
            Arc::clone(&vortex_source)
                as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
            path,
            raw.len() as u64,
        )])])
        .build();
        let exec = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            file_scan_config,
            vortex_source,
            aggs,
            needed_scan_cols: vec![0],
            col_to_aggs: vec![vec![0, 1, 2, 3, 4]],
            output_schema,
            output_mode: AggregateOutputMode::Single,
            // Exercise the uncompressed primitive tile-decode path directly.
            has_filter: true,
        }));

        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
            .await
            .expect("collect uncompressed primitive scalar exec");
        assert_eq!(batches.len(), 1);
        let rb = &batches[0];
        assert_eq!(
            rb.column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cnt")
                .value(0),
            expected_cnt
        );
        assert_eq!(
            rb.column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum")
                .value(0),
            expected_sum
        );
        let got_avg = rb
            .column(2)
            .as_any()
            .downcast_ref::<ArrowFloat64Array>()
            .expect("avg")
            .value(0);
        assert_eq!(
            got_avg.to_bits(),
            expected_avg.to_bits(),
            "production AVG must match bit-exact 4-lane reference: got={got_avg} expected={expected_avg}"
        );
        assert_eq!(
            rb.column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("min")
                .value(0),
            expected_min
        );
        assert_eq!(
            rb.column(4)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("max")
                .value(0),
            expected_max
        );

        let metrics = exec.metrics().expect("metrics");
        assert!(
            metrics
                .sum_by_name(PREPARED_TILES_CONSUMED_METRIC)
                .map_or(0, |v| v.as_usize())
                >= 2,
            "expected >= 2 borrowed primitive tiles consumed"
        );
        assert_eq!(
            metrics
                .sum_by_name(GENERIC_DECODE_SPANS_METRIC)
                .map_or(0, |v| v.as_usize()),
            0,
            "uncompressed primitive must not fall back to generic Arrow decode"
        );
        assert!(
            pool.peak_reserved() < size_of::<PrimitiveTileScratch<i64>>(),
            "production FusedScalarAggregateExec must NOT allocate PrimitiveTileScratch<i64> ({} B) for uncompressed primitive input; observed peak_reserved={} B",
            size_of::<PrimitiveTileScratch<i64>>(),
            pool.peak_reserved()
        );
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies both G1/G2 closeout memory invariants on
    /// [`FusedScalarAggregateExec`]:
    ///
    /// 1. Scheduling vectors (`MorselScheduler` `segments`, `slots`, and
    ///    `seed_claims`) are pre-admitted against [`FusedReservation`] BEFORE
    ///    allocation so a tight pool rejects large file-group scheduling
    ///    cleanly with [`DataFusionError::ResourcesExhausted`] and settles to
    ///    zero.
    /// 2. The emitted single-row output [`RecordBatch`] reservation stays
    ///    retained across yielding the batch until stream completion (`None`)
    ///    or early stream drop (for both non-empty and empty-input scans).
    ///
    /// # Panics
    ///
    /// Panics if tight scheduling OOM fails to reject, if output reservation
    /// drops before stream completion/drop, or if pool does not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scalar_exec_pre_admits_scheduler_and_retains_emitted_output_reservation() {
        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("val", DataType::Int8, false),
        ]));

        // 1. Scheduling pre-admission OOM: size the tight pool strictly above
        //    the worker's 4 KiB scratch floor (`MIN_SCRATCH_RESERVATION_BYTES`)
        //    and 1 byte below `MorselScheduler` + seed admission so scheduling
        //    pre-admission itself fails before any worker starts.
        let many_files: Vec<PartitionedFile> = (0..128_usize)
            .map(|i| PartitionedFile::new(format!("tenant/oom_sched_{i:03}.vortex"), 16 * 1024))
            .collect();
        let sched_exec = build_scalar_exec(
            Arc::clone(&schema),
            vec![FileGroup::new(many_files)],
            AggregateOutputMode::Single,
        );
        let sched_needed = MorselScheduler::estimated_bytes(&sched_exec.spec.file_scan_config, 8)
            .saturating_add(8_usize.saturating_mul(size_of::<(usize, RunningClaim)>()));
        assert!(
            sched_needed > MIN_SCRATCH_RESERVATION_BYTES,
            "scheduler footprint ({sched_needed} B) must exceed worker scratch floor ({MIN_SCRATCH_RESERVATION_BYTES} B)"
        );
        let store = Arc::new(InMemory::new());
        let tight_sched_pool: Arc<dyn MemoryPool> =
            Arc::new(GreedyMemoryPool::new(sched_needed.saturating_sub(1)));
        let tight_sched_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&tight_sched_pool))
                .build()
                .expect("tight sched runtime env"),
        );
        tight_sched_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let tight_sched_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(8))
                .with_runtime(tight_sched_env),
        );
        let err = collect(sched_exec as Arc<dyn ExecutionPlan>, tight_sched_ctx)
            .await
            .expect_err("tight pool must reject MorselScheduler scheduling allocation");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted from scheduler pre-admission, got {err:?}"
        );
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("FusedScalarAggregateExec[scheduler]"),
            "expected ResourcesExhausted from FusedScalarAggregateExec[scheduler], got: {err_msg}"
        );
        assert!(
            !err_msg.contains("FusedScalarAggregateExec[worker:"),
            "scheduler pre-admission must fail before worker startup, got: {err_msg}"
        );
        assert_eq!(tight_sched_pool.reserved(), 0);

        // 2. Non-empty output reservation retained until early stream drop.
        let (raw, _, _, _) = make_test_vortex_bytes(tenant, &schema, 5, 512);
        let path = "tenant/output_retain.vortex";
        store
            .put(&ObjectPath::from(path), raw.clone().into())
            .await
            .expect("put file");
        let retain_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let retain_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&retain_pool))
                .build()
                .expect("retain runtime env"),
        );
        retain_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let retain_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(1))
                .with_runtime(Arc::clone(&retain_env)),
        );
        let retain_exec = build_scalar_exec(
            Arc::clone(&schema),
            vec![FileGroup::new(vec![PartitionedFile::new(
                path,
                raw.len() as u64,
            )])],
            AggregateOutputMode::Single,
        );
        let mut stream = retain_exec
            .execute(0, Arc::clone(&retain_ctx))
            .expect("execute");
        let batch = stream
            .next()
            .await
            .expect("yields single row")
            .expect("batch ok");
        let expected_out_bytes = batch.get_array_memory_size();
        assert!(expected_out_bytes > 0);
        assert_eq!(
            retain_pool.reserved(),
            expected_out_bytes,
            "emitted batch reservation must stay held while stream is alive"
        );
        drop(stream);
        assert_eq!(
            retain_pool.reserved(),
            0,
            "dropping stream after yielding batch must settle output reservation to 0"
        );

        // 3. Empty-input output reservation retained until stream completion.
        let empty_exec = build_scalar_exec(schema, vec![], AggregateOutputMode::Single);
        let mut empty_stream = empty_exec.execute(0, retain_ctx).expect("execute empty");
        let empty_batch = empty_stream
            .next()
            .await
            .expect("yields empty-input row")
            .expect("empty batch ok");
        let expected_empty_bytes = empty_batch.get_array_memory_size();
        assert!(expected_empty_bytes > 0);
        assert_eq!(
            retain_pool.reserved(),
            expected_empty_bytes,
            "empty-input output batch reservation must stay held until stream completion"
        );
        assert!(empty_stream.next().await.is_none());
        assert_eq!(
            retain_pool.reserved(),
            0,
            "completing empty-input stream must settle output reservation to 0"
        );
    }

    /// Proves that dropping an active [`FusedScalarAggregateExec`] stream
    /// directly — WITHOUT cancelling an external parent [`CancellationToken`]
    /// and with [`ControlledObjectStore`]'s park gate left CLOSED — aborts all
    /// parked in-flight workers and settles all governed memory reservations to
    /// `0`.
    ///
    /// # Panics
    ///
    /// Panics if workers fail to overlap at the barrier/gate with live memory
    /// charges, if dropping the stream fails to abort workers while the gate
    /// remains closed, or if memory does not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn active_stream_drop_aborts_parked_workers_and_settles_memory_to_zero() {
        let tenant = DataTenantId::new_v7();
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "wyrd_ingested_at",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("val", DataType::Int8, false),
        ]));
        let backing = Arc::new(InMemory::new());
        let (raw0, _, _, _) = make_test_vortex_bytes(tenant, &schema, 1, 1_024);
        let (raw1, _, _, _) = make_test_vortex_bytes(tenant, &schema, 30, 1_024);
        let p0 = "tenant/drop_live_0.vortex";
        let p1 = "tenant/drop_live_1.vortex";
        backing
            .put(&ObjectPath::from(p0), raw0.clone().into())
            .await
            .expect("put p0");
        backing
            .put(&ObjectPath::from(p1), raw1.clone().into())
            .await
            .expect("put p1");

        let two_parked = Arc::new(Notify::new());
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let hold_store = Arc::new(
            ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&backing) as Arc<dyn ObjectStore>,
                2,
            )
            .with_park_gate(2, Arc::clone(&two_parked), release_rx),
        );
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let runtime_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("runtime env"),
        );
        runtime_env.register_object_store(
            ObjectStoreUrl::parse("memory://scalar-test")
                .expect("url")
                .as_ref(),
            Arc::clone(&hold_store) as Arc<dyn ObjectStore>,
        );
        // Plain TaskContext with NO external parent CancellationToken bound.
        let ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(runtime_env),
        );
        let exec = build_scalar_exec(
            schema,
            vec![FileGroup::new(vec![
                PartitionedFile::new(p0, raw0.len() as u64),
                PartitionedFile::new(p1, raw1.len() as u64),
            ])],
            AggregateOutputMode::Single,
        );

        let mut stream = exec.execute(0, ctx).expect("execute");
        {
            let notified = two_parked.notified();
            tokio::pin!(notified);
            let next_fut = stream.next();
            tokio::pin!(next_fut);
            tokio::select! {
                biased;
                res = tokio::time::timeout(Duration::from_secs(5), &mut notified) => {
                    res.expect("two workers must pass barrier and park at closed gate");
                }
                item = &mut next_fut => {
                    panic!("stream resolved unexpectedly while park gate remained closed: {item:?}");
                }
            }
        }

        assert!(
            hold_store.peak_active() >= 2,
            "two workers must have overlapped at the barrier, got peak_active={}",
            hold_store.peak_active()
        );
        assert_eq!(
            hold_store.current_active(),
            2,
            "both workers must still be parked inside ControlledObjectStore before drop(stream)"
        );
        assert!(
            pool.reserved() >= 2 * MIN_SCRATCH_RESERVATION_BYTES,
            "both parked workers must hold live memory reservations before drop(stream), got {} B",
            pool.reserved()
        );

        // Drop the active stream directly with the park gate still CLOSED and
        // no external parent token cancellation.
        drop(stream);

        let settled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if hold_store.current_active() == 0 && pool.reserved() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            settled.is_ok(),
            "active stream drop must abort parked workers and settle memory to 0 without opening gate (active={}, reserved={})",
            hold_store.current_active(),
            pool.reserved()
        );
        assert_eq!(hold_store.current_active(), 0);
        assert_eq!(pool.reserved(), 0);

        // Keep `release_tx` alive past teardown assertions so the park gate
        // remained closed the entire time.
        drop(release_tx);
    }

    /// Verifies `Q01` (`SELECT COUNT(*) WHERE adv_engine_id <> 0`) exact `Zoned`
    /// summary path skips all-zero, all-null, and all-nonzero zones and decodes
    /// ONLY mixed zones — even when the file is repartitioned into contiguous
    /// `0..size` byte ranges.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zoned_summary_q01_not_eq_zero_skips_pure_zones_and_decodes_only_mixed() {
        use std::num::NonZeroUsize;

        use datafusion::datasource::listing::FileRange;
        use datafusion::datasource::physical_plan::FileSource;
        use datafusion::logical_expr::Operator;
        use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
        use datafusion::physical_plan::filter_pushdown::PushedDown;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{PrimitiveArray, StructArray};
        use vortex::array::validity::Validity;
        use vortex::dtype::FieldNames;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::layout::LayoutStrategy;
        use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
        use vortex::layout::layouts::struct_::writer::StructStrategy;
        use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

        let vx_session = oracle_vortex_session();
        let zone_len = 512_usize;
        // 5 zones x 512 rows = 2,560 rows:
        // Zone 0: all 0s -> skipped (contributes 0)
        // Zone 1: all >0 with 100 NULLs -> skipped (contributes 412)
        // Zone 2: all NULLs -> skipped (contributes 0)
        // Zone 3: all <0 -> skipped (contributes 512)
        // Zone 4: mixed (0, 7, NULL) -> decoded!
        let mut vals: Vec<Option<i16>> = Vec::with_capacity(zone_len * 5);
        for _ in 0..zone_len {
            vals.push(Some(0));
        }
        for i in 0..zone_len {
            vals.push(if i < 100 { None } else { Some(5) });
        }
        for _ in 0..zone_len {
            vals.push(None);
        }
        for _ in 0..zone_len {
            vals.push(Some(-3));
        }
        for i in 0..zone_len {
            vals.push(match i % 3 {
                0 => Some(0),
                1 => Some(7),
                _ => None,
            });
        }
        let expected_count = i64::try_from(
            vals.iter()
                .filter(|v| matches!(v, Some(x) if *x != 0))
                .count(),
        )
        .expect("count fits i64");

        let struct_arr = StructArray::try_new(
            FieldNames::from(["adv_engine_id"]),
            vec![PrimitiveArray::from_option_iter(vals).into_array()],
            zone_len * 5,
            Validity::NonNullable,
        )
        .expect("struct");

        let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
        let chunked_flat: Arc<dyn LayoutStrategy> =
            Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
        let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
            chunked_flat,
            Arc::clone(&flat),
            ZonedLayoutOptions {
                block_size: NonZeroUsize::new(zone_len).expect("non-zero"),
                ..ZonedLayoutOptions::default()
            },
        ));
        let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
            zoned,
            RepartitionWriterOptions {
                block_size_minimum: 0,
                block_len_multiple: zone_len,
                block_size_target: None,
                canonicalize: false,
            },
        ));
        let root_strategy: Arc<dyn LayoutStrategy> =
            Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));
        let mut raw = Vec::new();
        vx_session
            .write_options()
            .with_strategy(root_strategy)
            .write(&mut raw, struct_arr.into_array().to_array_stream())
            .await
            .expect("write zoned");

        let file_size = raw.len() as u64;
        let mid = i64::try_from(file_size / 2).expect("mid");
        let end = i64::try_from(file_size).expect("end");

        let store = Arc::new(InMemory::new());
        let path = "q01/part-0.vortex";
        store
            .put(&ObjectPath::from(path), raw.into())
            .await
            .expect("put");

        let schema = Arc::new(Schema::new(vec![Field::new(
            "adv_engine_id",
            DataType::Int16,
            true,
        )]));
        let base_source = VortexSource::new(Arc::clone(&schema).into(), vx_session);
        let pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::new(Column::new("adv_engine_id", 0)),
            Operator::NotEq,
            Arc::new(Literal::new(ScalarValue::Int16(Some(0)))),
        ));
        let pushed = FileSource::try_pushdown_filters(
            &base_source,
            vec![pred],
            &datafusion::config::ConfigOptions::default(),
        )
        .expect("pushdown");
        assert!(
            pushed.filters.iter().all(|p| matches!(p, PushedDown::Yes)),
            "VortexSource must accept adv_engine_id <> 0"
        );
        let vortex_source = Arc::new(
            pushed
                .updated_node
                .expect("updated")
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .clone(),
        );

        // Repartition into 2 contiguous 0..size byte-range slices.
        let mut s0 = PartitionedFile::new(path, file_size);
        s0.range = Some(FileRange { start: 0, end: mid });
        let mut s1 = PartitionedFile::new(path, file_size);
        s1.range = Some(FileRange { start: mid, end });

        let fsc = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://q01-test").expect("url"),
            Arc::clone(&vortex_source) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![s0]), FileGroup::new(vec![s1])])
        .build();

        let out_schema = Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)]));
        let exec = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            file_scan_config: fsc,
            vortex_source,
            needed_scan_cols: Vec::new(),
            col_to_aggs: Vec::new(),
            aggs: vec![ScalarAggKind::CountStar],
            output_mode: AggregateOutputMode::Single,
            output_schema: out_schema,
            has_filter: true,
        }));

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let runtime_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("runtime"),
        );
        runtime_env.register_object_store(
            ObjectStoreUrl::parse("memory://q01-test")
                .expect("url")
                .as_ref(),
            store,
        );
        let task_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(runtime_env),
        );

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let batches = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, task_ctx)
            .await
            .expect("collect");
        assert_eq!(batches.len(), 1);
        let got = batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt")
            .value(0);
        assert_eq!(got, expected_count, "Q01 mixed-zone COUNT(*) must be exact");
        assert_eq!(pool.reserved(), 0, "pool must settle to 0");
    }

    /// Verifies `Q02`/`Q03` unfiltered exact `Zoned` / file-stats summary
    /// answers `COUNT(*)`, `SUM`, `AVG` (including `SumI128 > i64::MAX`),
    /// `MIN`, `MAX`, and all-null files with ZERO tile decodes
    /// (`prepared_tiles_consumed == 0`), AND falls back cleanly to tile scan on
    /// `SUM(i64)` overflow.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zoned_summary_q02_q03_unfiltered_exact_stats_and_overflow_fallback() {
        use datafusion::datasource::listing::FileRange;
        use datafusion::datasource::physical_plan::FileSource;

        let schema = Arc::new(Schema::new(vec![
            Field::new("adv_engine_id", DataType::Int16, true),
            Field::new("resolution_width", DataType::Int32, true),
            Field::new("user_id", DataType::Int64, true),
        ]));

        // File 0: normal values + huge `user_id` values whose sum exceeds `i64::MAX`.
        let n0 = 100_usize;
        let adv0: Vec<Option<i16>> = (0..n0)
            .map(|i| (i % 5 != 0).then(|| i16::try_from(i % 10).expect("fits i16")))
            .collect();
        let res0: Vec<Option<i32>> = (0..n0)
            .map(|i| (i % 7 != 0).then(|| 1000 + i32::try_from(i).expect("fits i32")))
            .collect();
        let uid0: Vec<Option<i64>> = (0..n0)
            .map(|i| (i % 10 != 0).then(|| (i64::MAX / 20) + i64::try_from(i).expect("fits i64")))
            .collect();

        // File 1: all-null file.
        let n1 = 32_usize;
        let adv1: Vec<Option<i16>> = vec![None; n1];
        let res1: Vec<Option<i32>> = vec![None; n1];
        let uid1: Vec<Option<i64>> = vec![None; n1];

        let expected_count_star = i64::try_from(n0 + n1).expect("fits i64");
        let expected_adv_sum: i64 = adv0.iter().flatten().map(|&v| i64::from(v)).sum();
        let res_non_null: Vec<i32> = res0.iter().flatten().copied().collect();
        let expected_res_avg =
            res_non_null.iter().map(|&v| f64::from(v)).sum::<f64>() / (res_non_null.len() as f64);
        let uid_non_null: Vec<i64> = uid0.iter().flatten().copied().collect();
        let expected_uid_sum_i128: i128 = uid_non_null.iter().map(|&v| i128::from(v)).sum();
        assert!(
            expected_uid_sum_i128 > i128::from(i64::MAX),
            "test fixture user_id sum must exceed i64::MAX"
        );
        let expected_uid_avg = (expected_uid_sum_i128 as f64) / (uid_non_null.len() as f64);
        let expected_uid_min = *uid_non_null.iter().min().expect("min");
        let expected_uid_max = *uid_non_null.iter().max().expect("max");
        let expected_uid_wrap_sum: i64 =
            uid_non_null.iter().copied().fold(0_i64, i64::wrapping_add);

        let tenant = DataTenantId::new_v7();
        let write_part = |adv: Vec<Option<i16>>, res: Vec<Option<i32>>, uid: Vec<Option<i64>>| {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(arrow::array::Int16Array::from(adv)),
                    Arc::new(arrow::array::Int32Array::from(res)),
                    Arc::new(Int64Array::from(uid)),
                ],
            )
            .expect("batch");
            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::<u8>::new(),
                &schema,
                "q02_q03",
                VortexWriterOptions::default(),
            )
            .expect("writer");
            writer.write(&batch).expect("write");
            let (_, _, bytes) = writer.finish(tenant, None).expect("finish");
            bytes
        };

        let raw0 = write_part(adv0, res0, uid0);
        let raw1 = write_part(adv1, res1, uid1);

        let store = Arc::new(InMemory::new());
        store
            .put(&ObjectPath::from("q02_q03/f0.vortex"), raw0.clone().into())
            .await
            .expect("put f0");
        store
            .put(&ObjectPath::from("q02_q03/f1.vortex"), raw1.clone().into())
            .await
            .expect("put f1");

        // Repartition f0 into 2 contiguous 0..size slices to verify coalescing.
        let s0 = raw0.len() as u64;
        let m0 = i64::try_from(s0 / 2).expect("m0");
        let e0 = i64::try_from(s0).expect("e0");
        let mut f0_a = PartitionedFile::new("q02_q03/f0.vortex", s0);
        f0_a.range = Some(FileRange { start: 0, end: m0 });
        let mut f0_b = PartitionedFile::new("q02_q03/f0.vortex", s0);
        f0_b.range = Some(FileRange { start: m0, end: e0 });
        let f1 = PartitionedFile::new("q02_q03/f1.vortex", raw1.len() as u64);

        let vx_session = oracle_vortex_session();
        let vortex_source = Arc::new(VortexSource::new(Arc::clone(&schema).into(), vx_session));
        let fsc = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://q02-q03").expect("url"),
            Arc::clone(&vortex_source) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![
            FileGroup::new(vec![f0_a, f1]),
            FileGroup::new(vec![f0_b]),
        ])
        .build();

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let runtime_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("runtime"),
        );
        runtime_env.register_object_store(
            ObjectStoreUrl::parse("memory://q02-q03")
                .expect("url")
                .as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let task_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(runtime_env),
        );

        // 1. Q02 + Q03 combined: COUNT(*), SUM(adv), AVG(res), AVG(uid), MIN(uid), MAX(uid).
        let aggs = vec![
            ScalarAggKind::CountStar,
            ScalarAggKind::Sum {
                col_idx: 0,
                input_type: DataType::Int16,
                output_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Avg {
                col_idx: 1,
                input_type: DataType::Int32,
                input_nullable: true,
            },
            ScalarAggKind::Avg {
                col_idx: 2,
                input_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Min {
                col_idx: 2,
                data_type: DataType::Int64,
                input_nullable: true,
            },
            ScalarAggKind::Max {
                col_idx: 2,
                data_type: DataType::Int64,
                input_nullable: true,
            },
        ];
        let out_schema = Arc::new(Schema::new(vec![
            Field::new("cnt", DataType::Int64, false),
            Field::new("sum_adv", DataType::Int64, true),
            Field::new("avg_res", DataType::Float64, true),
            Field::new("avg_uid", DataType::Float64, true),
            Field::new("min_uid", DataType::Int64, true),
            Field::new("max_uid", DataType::Int64, true),
        ]));
        let exec = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            file_scan_config: fsc.clone(),
            vortex_source: Arc::clone(&vortex_source),
            needed_scan_cols: vec![0, 1, 2],
            col_to_aggs: FusedScalarSpec::build_col_to_aggs(3, &aggs),
            aggs,
            output_mode: AggregateOutputMode::Single,
            output_schema: out_schema,
            has_filter: false,
        }));

        let _diag_guard = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let batches = collect(
            Arc::clone(&exec) as Arc<dyn ExecutionPlan>,
            Arc::clone(&task_ctx),
        )
        .await
        .expect("collect q02/q03");
        let rb = &batches[0];
        assert_eq!(
            rb.column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("cnt")
                .value(0),
            expected_count_star
        );
        assert_eq!(
            rb.column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum_adv")
                .value(0),
            expected_adv_sum
        );
        assert!(
            (rb.column(2)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("avg_res")
                .value(0)
                - expected_res_avg)
                .abs()
                < 1e-9
        );
        assert!(
            (rb.column(3)
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("avg_uid")
                .value(0)
                - expected_uid_avg)
                .abs()
                / expected_uid_avg.abs()
                < 1e-12
        );
        assert_eq!(
            rb.column(4)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("min_uid")
                .value(0),
            expected_uid_min
        );
        assert_eq!(
            rb.column(5)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("max_uid")
                .value(0),
            expected_uid_max
        );
        let tiles_q02_q03 = exec
            .metrics()
            .expect("metrics")
            .sum_by_name(PREPARED_TILES_CONSUMED_METRIC)
            .map_or(0, |v| v.as_usize());
        assert_eq!(
            tiles_q02_q03, 0,
            "Q02/Q03 exact Zoned/file stats must answer with 0 tile decodes"
        );

        // 2. Overflow fallback: SUM(user_id) exceeds i64::MAX -> must fall back
        //    cleanly to tile scan and match DataFusion wrapping Int64 sum.
        let overflow_aggs = vec![ScalarAggKind::Sum {
            col_idx: 0,
            input_type: DataType::Int64,
            output_type: DataType::Int64,
            input_nullable: true,
        }];
        let overflow_exec = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            file_scan_config: fsc,
            vortex_source,
            needed_scan_cols: vec![2],
            col_to_aggs: vec![vec![0]],
            aggs: overflow_aggs,
            output_mode: AggregateOutputMode::Single,
            output_schema: Arc::new(Schema::new(vec![Field::new(
                "sum_uid",
                DataType::Int64,
                true,
            )])),
            has_filter: false,
        }));
        let overflow_batches = collect(
            Arc::clone(&overflow_exec) as Arc<dyn ExecutionPlan>,
            task_ctx,
        )
        .await
        .expect("collect overflow");
        assert_eq!(
            overflow_batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("sum_uid")
                .value(0),
            expected_uid_wrap_sum
        );
        let overflow_tiles = overflow_exec
            .metrics()
            .expect("metrics")
            .sum_by_name(PREPARED_TILES_CONSUMED_METRIC)
            .map_or(0, |v| v.as_usize());
        assert!(
            overflow_tiles > 0,
            "i64 SUM overflow must fall back to tile scan, got tiles={overflow_tiles}"
        );
        assert_eq!(pool.reserved(), 0, "pool must settle to 0");

        // 3. Tight MemoryPool pre-admission: a 64-byte pool cannot admit
        //    zoned_sched_res or scheduler and must fail cleanly with 0 reserved.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        let tight_rt = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&tight_pool))
                .build()
                .expect("tight runtime"),
        );
        tight_rt.register_object_store(
            ObjectStoreUrl::parse("memory://q02-q03")
                .expect("url")
                .as_ref(),
            store,
        );
        let tight_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(tight_rt),
        );
        let err = collect(Arc::clone(&exec) as Arc<dyn ExecutionPlan>, tight_ctx)
            .await
            .expect_err("64 B pool must reject scalar execution");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted under 64 B pool, got {err:?}"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "tight pool must settle to 0 after pre-admission refusal"
        );
    }

    /// Verifies that `FusedScalarAggregateExec` opens and scans each file once
    /// per claim rather than once per morsel or once per mixed zone:
    ///
    /// 1. A `Zoned` file with 4 non-contiguous mixed zones under `col <> 0`
    ///    (`Q01` pattern) opens and builds a scan exactly once (`files_opened == 1`,
    ///    `scans_built == 1`) instead of 4 times.
    /// 2. A multi-morsel `VortexAccessPlan` row-range file with 16 atomic
    ///    morsel units across 2 workers (`startup_claim_units = 2`, 8 claims)
    ///    opens and builds a scan once per claim (`files_opened == 8`,
    ///    `scans_built == 8`) instead of once per morsel (`16`).
    ///
    /// # Panics
    ///
    /// Panics if fixture construction, execution, or metric/count assertions fail.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multi_morsel_and_multi_mixed_zone_scan_once_per_claim() {
        use std::num::NonZeroUsize;

        use datafusion::datasource::physical_plan::FileSource;
        use datafusion::logical_expr::Operator;
        use datafusion::physical_expr::expressions::{BinaryExpr, Column, Literal};
        use datafusion::physical_plan::filter_pushdown::PushedDown;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{ConstantArray, PrimitiveArray, StructArray};
        use vortex::array::validity::Validity;
        use vortex::dtype::FieldNames;
        use vortex::file::WriteOptionsSessionExt as _;
        use vortex::layout::LayoutStrategy;
        use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
        use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
        use vortex::layout::layouts::repartition::{RepartitionStrategy, RepartitionWriterOptions};
        use vortex::layout::layouts::struct_::writer::StructStrategy;
        use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

        let vx_session = oracle_vortex_session();
        let store = Arc::new(InMemory::new());

        // Part 1: 1 Zoned file with 8 zones (4 non-contiguous mixed zones
        // interleaved with 4 pure-zero / pure-nonzero zones).
        let zone_len = 512_usize;
        let mut vals: Vec<Option<i16>> = Vec::with_capacity(zone_len * 8);
        for z in 0..8_usize {
            if z % 2 == 0 {
                // Mixed zone: 0, 5, NULL.
                for i in 0..zone_len {
                    vals.push(match i % 3 {
                        0 => Some(0),
                        1 => Some(5),
                        _ => None,
                    });
                }
            } else if z == 1 || z == 5 {
                // Pure zero zone -> skipped.
                for _ in 0..zone_len {
                    vals.push(Some(0));
                }
            } else {
                // Pure nonzero zone -> answered from zone stats.
                for _ in 0..zone_len {
                    vals.push(Some(9));
                }
            }
        }
        let expected_q01 = i64::try_from(
            vals.iter()
                .filter(|v| matches!(v, Some(x) if *x != 0))
                .count(),
        )
        .expect("fits i64");

        let struct_arr = StructArray::try_new(
            FieldNames::from(["adv_engine_id"]),
            vec![PrimitiveArray::from_option_iter(vals).into_array()],
            zone_len * 8,
            Validity::NonNullable,
        )
        .expect("struct");

        let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
        let chunked_flat: Arc<dyn LayoutStrategy> =
            Arc::new(ChunkedLayoutStrategy::new(Arc::clone(&flat)));
        let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
            chunked_flat,
            Arc::clone(&flat),
            ZonedLayoutOptions {
                block_size: NonZeroUsize::new(zone_len).expect("non-zero"),
                ..ZonedLayoutOptions::default()
            },
        ));
        let repartition: Arc<dyn LayoutStrategy> = Arc::new(RepartitionStrategy::new(
            zoned,
            RepartitionWriterOptions {
                block_size_minimum: 0,
                block_len_multiple: zone_len,
                block_size_target: None,
                canonicalize: false,
            },
        ));
        let root_strategy: Arc<dyn LayoutStrategy> =
            Arc::new(StructStrategy::new(Arc::clone(&flat), repartition));
        let mut raw_q01 = Vec::new();
        vx_session
            .write_options()
            .with_strategy(root_strategy)
            .write(&mut raw_q01, struct_arr.into_array().to_array_stream())
            .await
            .expect("write zoned");
        let q01_size = u64::try_from(raw_q01.len()).expect("fits u64");
        let q01_path = "multi_claim/q01_mixed.vortex";
        store
            .put(&ObjectPath::from(q01_path), raw_q01.into())
            .await
            .expect("put q01");

        let schema = Arc::new(Schema::new(vec![Field::new(
            "adv_engine_id",
            DataType::Int16,
            true,
        )]));
        let base_source = VortexSource::new(Arc::clone(&schema).into(), vx_session.clone());
        let pred: Arc<dyn PhysicalExpr> = Arc::new(BinaryExpr::new(
            Arc::new(Column::new("adv_engine_id", 0)),
            Operator::NotEq,
            Arc::new(Literal::new(ScalarValue::Int16(Some(0)))),
        ));
        let pushed = FileSource::try_pushdown_filters(
            &base_source,
            vec![pred],
            &datafusion::config::ConfigOptions::default(),
        )
        .expect("pushdown");
        assert!(pushed.filters.iter().all(|p| matches!(p, PushedDown::Yes)));
        let vortex_source = Arc::new(
            pushed
                .updated_node
                .expect("updated")
                .downcast_ref::<VortexSource>()
                .expect("VortexSource")
                .clone(),
        );
        let fsc_q01 = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://multi-claim").expect("url"),
            Arc::clone(&vortex_source) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![PartitionedFile::new(
            q01_path, q01_size,
        )])])
        .build();
        let out_schema = Arc::new(Schema::new(vec![Field::new("cnt", DataType::Int64, false)]));
        let exec_q01 = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            file_scan_config: fsc_q01,
            vortex_source: Arc::clone(&vortex_source),
            needed_scan_cols: Vec::new(),
            col_to_aggs: Vec::new(),
            aggs: vec![ScalarAggKind::CountStar],
            output_mode: AggregateOutputMode::Single,
            output_schema: Arc::clone(&out_schema),
            has_filter: true,
        }));

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let runtime_env = Arc::new(
            RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&pool))
                .build()
                .expect("runtime"),
        );
        runtime_env.register_object_store(
            ObjectStoreUrl::parse("memory://multi-claim")
                .expect("url")
                .as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let task_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(SessionConfig::new().with_target_partitions(2))
                .with_runtime(Arc::clone(&runtime_env)),
        );

        let batches = collect(
            Arc::clone(&exec_q01) as Arc<dyn ExecutionPlan>,
            Arc::clone(&task_ctx),
        )
        .await
        .expect("collect q01");
        let got_q01 = batches[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt")
            .value(0);
        assert_eq!(
            got_q01, expected_q01,
            "multi-mixed-zone COUNT(*) must be exact"
        );
        let metrics_q01 = exec_q01.metrics().expect("q01 metrics");
        assert_eq!(
            metrics_q01
                .sum_by_name(FILES_OPENED_METRIC)
                .map(|m| m.as_usize()),
            Some(1),
            "4 non-contiguous mixed zones in 1 file must open the file once, not 4 times"
        );
        assert_eq!(
            metrics_q01
                .sum_by_name(SCANS_BUILT_METRIC)
                .map(|m| m.as_usize()),
            Some(1),
            "4 non-contiguous mixed zones in 1 file must build 1 scan, not 4"
        );
        drop(batches);
        assert_eq!(pool.reserved(), 0);

        // Part 2: 1 file with 16 atomic row-morsel units (16 * 262,144 = 4,194,304 rows)
        // under target_partitions = 2 -> startup_claim_units(16, 2, 1, 64) = 2 ->
        // 8 claims of 2 units each. Coalescing each claim opens/scans <= 8 times
        // instead of 16 times (once per morsel unit).
        let total_rows = 16 * 262_144_usize;
        let const_col = ConstantArray::new(1_i16, total_rows).into_array();
        let big_struct = StructArray::try_new(
            FieldNames::from(["adv_engine_id"]),
            vec![const_col],
            total_rows,
            Validity::NonNullable,
        )
        .expect("big struct");
        let mut raw_big = Vec::new();
        vx_session
            .write_options()
            .write(&mut raw_big, big_struct.into_array().to_array_stream())
            .await
            .expect("write big constant file");
        let big_size = u64::try_from(raw_big.len()).expect("fits u64");
        let big_path = "multi_claim/big_16_units.vortex";
        store
            .put(&ObjectPath::from(big_path), raw_big.into())
            .await
            .expect("put big");

        let mut big_pf = PartitionedFile::new(big_path, big_size);
        big_pf.extensions.insert(
            VortexAccessPlan::default().with_row_range(0..u64::try_from(total_rows).expect("u64")),
        );
        let fsc_big = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://multi-claim").expect("url"),
            Arc::clone(&vortex_source) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![big_pf])])
        .build();
        let exec_big = Arc::new(FusedScalarAggregateExec::from_spec(FusedScalarSpec {
            file_scan_config: fsc_big,
            vortex_source,
            needed_scan_cols: Vec::new(),
            col_to_aggs: Vec::new(),
            aggs: vec![ScalarAggKind::CountStar],
            output_mode: AggregateOutputMode::Single,
            output_schema: out_schema,
            has_filter: true,
        }));

        let batches_big = collect(Arc::clone(&exec_big) as Arc<dyn ExecutionPlan>, task_ctx)
            .await
            .expect("collect big");
        let got_big = batches_big[0]
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("cnt")
            .value(0);
        assert_eq!(
            got_big,
            i64::try_from(total_rows).expect("fits i64"),
            "multi-morsel COUNT(*) must be exact"
        );
        let metrics_big = exec_big.metrics().expect("big metrics");
        let opens_big = metrics_big
            .sum_by_name(FILES_OPENED_METRIC)
            .map_or(0, |m| m.as_usize());
        let scans_big = metrics_big
            .sum_by_name(SCANS_BUILT_METRIC)
            .map_or(0, |m| m.as_usize());
        assert_eq!(
            opens_big, 8,
            "16 units with startup_claim_units=2 must open once per claim (8), not once per morsel (16)"
        );
        assert_eq!(
            scans_big, 8,
            "16 units with startup_claim_units=2 must build 1 scan per claim (8), not once per morsel (16)"
        );
        drop(batches_big);
        assert_eq!(pool.reserved(), 0);
    }
}
