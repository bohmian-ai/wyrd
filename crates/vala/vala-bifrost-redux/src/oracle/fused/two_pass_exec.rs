//! [`FusedTwoPassTopKExec`] and [`TwoPassDeclinedMarkerExec`]: physical
//! execution operators for Journey 3.5 restricted two-pass grouped Top-K
//! (`GROUP BY scalar, composite ORDER BY COUNT(*) DESC [, scalar ASC|DESC]
//! LIMIT K [OFFSET O]`).
//!
//! When complete-domain coverage and soundness preconditions are proven by
//! [`TwoPassAdmissionSpec`], [`FusedTwoPassTopKExec`] runs:
//! 1. **Pass 1**: exact global scalar-key counting in [`TwoPassAdmissionState`]
//!    across all selected files/partitions, then candidate selection via
//!    [`TwoPassAdmissionState::select_candidates_for_spec`].
//! 2. **Pass 2**: exact composite-group aggregation of **all** selected rows
//!    belonging to admitted scalar keys (including `NULL` when conservatively
//!    admitted), followed by exact Top-K + `OFFSET` sorting and emission.
//!
//! When a grouped Top-K shape declines two-pass admission (split-worker
//! `Partial` mode, `HAVING`, non-count primary sort, etc.),
//! [`TwoPassDeclinedMarkerExec`] emits `two_pass_declined = 1` when work
//! diagnostics are enabled and delegates unchanged to the ordinary plan.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, BinaryViewArray, BinaryViewBuilder, BooleanArray,
    BooleanBuilder, Date32Array, Date64Array, DictionaryArray, Int8Array, Int16Array, Int32Array,
    Int64Array, LargeBinaryArray, LargeBinaryBuilder, LargeStringArray, LargeStringBuilder,
    RecordBatch, StringArray, StringBuilder, StringViewArray, StringViewBuilder,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow::datatypes::{
    ArrowDictionaryKeyType, DataType, Int8Type, Int16Type, Int32Type, Int64Type, SchemaRef,
    TimeUnit, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_expr::{EquivalenceProperties, LexOrdering};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use futures_util::StreamExt as _;
use futures_util::stream;
use object_store::ObjectStore;
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;
use vortex_datafusion::VortexSource;

use super::admission::{
    SecondaryScalarOrder, TWO_PASS_ADMITTED_KEYS_METRIC, TWO_PASS_DECLINED_METRIC,
    TWO_PASS_ELIMINATED_ROWS_METRIC, TwoPassAdmission, TwoPassAdmissionSpec, TwoPassAdmissionState,
};
use super::distinct_exec::scan_batch_to_record_batch;
use super::memory::FusedReservation;
use super::work_diagnostics_enabled;

/// Output column projection kind for [`FusedTwoPassTopKSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TwoPassOutputCol {
    /// Emits group column `pos` from [`FusedTwoPassTopKSpec::group_scan_cols`].
    GroupCol(usize),
    /// Emits the `Int64` `COUNT(*)` column.
    CountStar,
}

/// Immutable physical specification of one [`FusedTwoPassTopKExec`].
#[derive(Clone)]
pub(crate) struct FusedTwoPassTopKSpec {
    /// Underlying DataFusion file scan configuration owning all selected files.
    pub(crate) file_scan_config: FileScanConfig,
    /// Underlying Vortex file source carrying session, caches, and predicate.
    pub(crate) vortex_source: Arc<VortexSource>,
    /// Raw Arrow schema emitted by [`Self::vortex_source`].
    pub(crate) raw_schema: SchemaRef,
    /// `(raw_scan_col_idx, output_data_type)` for every `GROUP BY` column.
    pub(crate) group_scan_cols: Vec<(usize, DataType)>,
    /// Index into [`Self::group_scan_cols`] for the pass-1 scalar key column.
    pub(crate) scalar_group_pos: usize,
    /// Validated restricted two-pass admission specification.
    pub(crate) admission_spec: TwoPassAdmissionSpec,
    /// Maps each output column in [`Self::output_schema`] to a group column or `COUNT(*)`.
    pub(crate) output_col_map: Vec<TwoPassOutputCol>,
    /// Exact Arrow output schema emitted by this operator.
    pub(crate) output_schema: SchemaRef,
    /// Output sort ordering preserved on [`Self::output_schema`].
    pub(crate) output_ordering: Option<LexOrdering>,
    /// Whether [`Self::vortex_source`] carries a pushed-down filter predicate.
    pub(crate) has_filter: bool,
}

/// Fused restricted two-pass grouped Top-K physical operator over
/// [`VortexSource`].
pub(crate) struct FusedTwoPassTopKExec {
    /// Immutable operator specification.
    spec: Arc<FusedTwoPassTopKSpec>,
    /// DataFusion physical plan properties (1 partition, final emission).
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry.
    metrics: ExecutionPlanMetricsSet,
}

impl FusedTwoPassTopKExec {
    /// Constructs a new [`FusedTwoPassTopKExec`] from `spec`.
    #[must_use]
    pub(crate) fn from_spec(spec: FusedTwoPassTopKSpec) -> Self {
        let eq_props = match &spec.output_ordering {
            Some(ord) => EquivalenceProperties::new_with_orderings(
                Arc::clone(&spec.output_schema),
                [ord.clone()],
            ),
            None => EquivalenceProperties::new(Arc::clone(&spec.output_schema)),
        };
        let properties = Arc::new(PlanProperties::new(
            eq_props,
            Partitioning::UnknownPartitioning(1),
            EmissionType::Final,
            Boundedness::Bounded,
        ));
        Self {
            spec: Arc::new(spec),
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
        }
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
        })
    }
}

impl Debug for FusedTwoPassTopKExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FusedTwoPassTopKExec")
            .field("limit", &self.spec.admission_spec.limit())
            .field("offset", &self.spec.admission_spec.offset())
            .field("group_cols", &self.spec.group_scan_cols.len())
            .field("has_filter", &self.spec.has_filter)
            .finish_non_exhaustive()
    }
}

impl DisplayAs for FusedTwoPassTopKExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "FusedTwoPassTopKExec: limit={}, offset={}, group_cols={}, filter={}",
            self.spec.admission_spec.limit(),
            self.spec.admission_spec.offset(),
            self.spec.group_scan_cols.len(),
            self.spec.has_filter,
        )
    }
}

impl ExecutionPlan for FusedTwoPassTopKExec {
    fn name(&self) -> &'static str {
        "FusedTwoPassTopKExec"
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
        Vec::new()
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        if !children.is_empty() {
            return Err(DataFusionError::Internal(format!(
                "FusedTwoPassTopKExec expected 0 children, got {}",
                children.len()
            )));
        }
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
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
        enum TwoPassStreamState {
            Pending {
                spec: Arc<FusedTwoPassTopKSpec>,
                context: Arc<TaskContext>,
                baseline: BaselineMetrics,
                diag_metrics: Option<(
                    datafusion::physical_plan::metrics::Count,
                    datafusion::physical_plan::metrics::Count,
                )>,
            },
            Emitted {
                _output_reservation: Option<FusedReservation>,
            },
        }

        if partition != 0 {
            return Err(DataFusionError::Internal(format!(
                "FusedTwoPassTopKExec partition {partition} out of bounds for 1 partition"
            )));
        }

        let spec = Arc::clone(&self.spec);
        let schema = Arc::clone(&spec.output_schema);
        let baseline = BaselineMetrics::new(&self.metrics, partition);
        let diag_metrics = work_diagnostics_enabled().then(|| {
            (
                MetricBuilder::new(&self.metrics).counter(TWO_PASS_ADMITTED_KEYS_METRIC, partition),
                MetricBuilder::new(&self.metrics)
                    .counter(TWO_PASS_ELIMINATED_ROWS_METRIC, partition),
            )
        });

        let stream = stream::unfold(
            TwoPassStreamState::Pending {
                spec,
                context,
                baseline,
                diag_metrics,
            },
            |state| async move {
                match state {
                    TwoPassStreamState::Pending {
                        spec,
                        context,
                        baseline,
                        diag_metrics,
                    } => {
                        let _timer = baseline.elapsed_compute().timer();
                        match execute_two_pass_top_k(spec, context, diag_metrics).await {
                            Ok((batch, output_reservation)) => {
                                baseline.record_output(batch.num_rows());
                                Some((
                                    Ok(batch),
                                    TwoPassStreamState::Emitted {
                                        _output_reservation: output_reservation,
                                    },
                                ))
                            }
                            Err(err) => Some((
                                Err(err),
                                TwoPassStreamState::Emitted {
                                    _output_reservation: None,
                                },
                            )),
                        }
                    }
                    TwoPassStreamState::Emitted {
                        _output_reservation,
                    } => None,
                }
            },
        );

        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, stream)))
    }
}

/// Lightweight pass-through wrapper that records `two_pass_declined = 1` when
/// work diagnostics are enabled and delegates execution unchanged to `input`.
pub(crate) struct TwoPassDeclinedMarkerExec {
    /// Underlying ordinary DataFusion execution plan.
    input: Arc<dyn ExecutionPlan>,
    /// Per-execution metrics registry.
    metrics: ExecutionPlanMetricsSet,
}

impl TwoPassDeclinedMarkerExec {
    /// Wraps `input` in a pass-through marker that records
    /// [`TWO_PASS_DECLINED_METRIC`] on execution when work diagnostics are
    /// enabled.
    #[must_use]
    pub(crate) fn new(input: Arc<dyn ExecutionPlan>) -> Self {
        Self {
            input,
            metrics: ExecutionPlanMetricsSet::new(),
        }
    }
}

impl Debug for TwoPassDeclinedMarkerExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoPassDeclinedMarkerExec")
            .field("input", &self.input.name())
            .finish_non_exhaustive()
    }
}

impl DisplayAs for TwoPassDeclinedMarkerExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "TwoPassDeclinedMarkerExec")
    }
}

impl ExecutionPlan for TwoPassDeclinedMarkerExec {
    fn name(&self) -> &'static str {
        "TwoPassDeclinedMarkerExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        self.input.properties()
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
        vec![&self.input]
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        if children.len() != 1 {
            return Err(DataFusionError::Internal(format!(
                "TwoPassDeclinedMarkerExec expected 1 child, got {}",
                children.len()
            )));
        }
        let child = children.into_iter().next().expect("length checked to be 1");
        Ok(Arc::new(Self::new(child)))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self::new(Arc::clone(&self.input))))
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        if partition == 0 && work_diagnostics_enabled() {
            MetricBuilder::new(&self.metrics)
                .counter(TWO_PASS_DECLINED_METRIC, 0)
                .add(1);
        }
        self.input.execute(partition, context)
    }
}

/// Owned typed key value used for Pass-2 composite group keys and sorting.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum CompositeKeyVal {
    /// SQL `NULL`.
    Null,
    /// Boolean value.
    Bool(bool),
    /// Signed 64-bit integer (covering `Int8`/`Int16`/`Int32`/`Int64`/`Date32`/`Date64`/`Timestamp`).
    Int64(i64),
    /// Unsigned 64-bit integer (covering `UInt8`/`UInt16`/`UInt32`/`UInt64`).
    UInt64(u64),
    /// UTF-8 string value.
    Str(String),
    /// Binary byte sequence.
    Bytes(Vec<u8>),
}

impl CompositeKeyVal {
    /// Estimates extra heap bytes owned beyond `size_of::<Self>()`.
    #[inline]
    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Str(s) => s.capacity(),
            Self::Bytes(b) => b.capacity(),
            Self::Null | Self::Bool(_) | Self::Int64(_) | Self::UInt64(_) => 0,
        }
    }

    /// Compares two values using SQL sort direction and null ordering.
    fn cmp_with_order(&self, other: &Self, descending: bool, nulls_first: bool) -> Ordering {
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Null, _) => {
                if nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, Self::Null) => {
                if nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (a, b) => {
                let ord = a.cmp(b);
                if descending { ord.reverse() } else { ord }
            }
        }
    }
}

/// Typed Pass-1 admission result dispatching `is_admitted` without boxing per row.
enum TypedAdmission {
    /// UTF-8 scalar key admission.
    Str(TwoPassAdmission<String>),
    /// Binary scalar key admission.
    Bytes(TwoPassAdmission<Vec<u8>>),
    /// Signed integer scalar key admission.
    Int64(TwoPassAdmission<i64>),
    /// Unsigned integer scalar key admission.
    UInt64(TwoPassAdmission<u64>),
    /// Boolean scalar key admission.
    Bool(TwoPassAdmission<bool>),
}

impl TypedAdmission {
    /// Returns total admitted keys (including `NULL` when conservatively admitted).
    fn admitted_key_count(&self) -> usize {
        match self {
            Self::Str(a) => a.admitted_key_count(),
            Self::Bytes(a) => a.admitted_key_count(),
            Self::Int64(a) => a.admitted_key_count(),
            Self::UInt64(a) => a.admitted_key_count(),
            Self::Bool(a) => a.admitted_key_count(),
        }
    }

    /// Returns total eliminated rows before Pass 2.
    fn eliminated_rows(&self) -> u64 {
        match self {
            Self::Str(a) => a.eliminated_rows(),
            Self::Bytes(a) => a.eliminated_rows(),
            Self::Int64(a) => a.eliminated_rows(),
            Self::UInt64(a) => a.eliminated_rows(),
            Self::Bool(a) => a.eliminated_rows(),
        }
    }

    /// Returns `true` when `val` is admitted into Pass 2.
    fn is_admitted(&self, val: &CompositeKeyVal) -> bool {
        match (self, val) {
            (Self::Str(a), CompositeKeyVal::Null) => a.is_admitted(None),
            (Self::Str(a), CompositeKeyVal::Str(s)) => a.is_admitted(Some(s)),
            (Self::Bytes(a), CompositeKeyVal::Null) => a.is_admitted(None),
            (Self::Bytes(a), CompositeKeyVal::Bytes(b)) => a.is_admitted(Some(b)),
            (Self::Int64(a), CompositeKeyVal::Null) => a.is_admitted(None),
            (Self::Int64(a), CompositeKeyVal::Int64(i)) => a.is_admitted(Some(i)),
            (Self::UInt64(a), CompositeKeyVal::Null) => a.is_admitted(None),
            (Self::UInt64(a), CompositeKeyVal::UInt64(u)) => a.is_admitted(Some(u)),
            (Self::Bool(a), CompositeKeyVal::Null) => a.is_admitted(None),
            (Self::Bool(a), CompositeKeyVal::Bool(b)) => a.is_admitted(Some(b)),
            _ => false,
        }
    }
}

/// Returns `true` when `dt` is a supported scalar or composite group key type
/// for [`FusedTwoPassTopKExec`].
#[must_use]
pub(crate) fn is_supported_two_pass_key_type(dt: &DataType) -> bool {
    let logical = match dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };
    matches!(
        logical,
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::Boolean
            | DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
    )
}

/// Executes Pass 1 (exact global scalar-key counts + candidate admission) and
/// Pass 2 (composite aggregation over admitted keys only + final Top-K/OFFSET
/// sort and emission).
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, memory
/// exhaustion, or Arrow batch construction failure.
async fn execute_two_pass_top_k(
    spec: Arc<FusedTwoPassTopKSpec>,
    context: Arc<TaskContext>,
    diag_metrics: Option<(
        datafusion::physical_plan::metrics::Count,
        datafusion::physical_plan::metrics::Count,
    )>,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    if spec.admission_spec.limit() == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    let pool = Arc::clone(context.memory_pool());
    let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
        .ok()
        .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));

    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        attempt_cancel.clone(),
        Some(Arc::clone(&pool)),
    );

    let files: Vec<(usize, PartitionedFile)> = spec
        .file_scan_config
        .file_groups
        .iter()
        .enumerate()
        .flat_map(|(group_idx, group)| {
            group
                .files()
                .iter()
                .cloned()
                .map(move |file| (group_idx, file))
        })
        .collect();

    if files.is_empty() {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;

    // Pass 1: exact global scalar-key counting and candidate admission.
    let admission =
        run_pass1_admission(&spec, &files, &object_store, attempt_cancel.as_ref(), &pool).await?;

    if let Some((admitted_counter, eliminated_counter)) = &diag_metrics {
        admitted_counter.add(admission.admitted_key_count());
        eliminated_counter.add(usize::try_from(admission.eliminated_rows()).unwrap_or(usize::MAX));
    }

    if admission.admitted_key_count() == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    // Pass 2: aggregate ALL rows belonging to admitted scalar keys into full
    // composite groups while keeping `admission` (and its Pass-1 candidate-set
    // reservation) live throughout Pass 2.
    let (mut composite_counts, mut pass2_reservation) = run_pass2_composite_agg(
        &spec,
        &files,
        &object_store,
        attempt_cancel.as_ref(),
        &pool,
        &admission,
    )
    .await?;

    // Pass 2 is complete; drop the Pass-1 candidate set and release its
    // reservation before selecting the top `offset + limit` winners in place.
    drop(admission);

    let offset = spec.admission_spec.offset();
    let limit = spec.admission_spec.limit();
    if offset >= composite_counts.len() || limit == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }
    let end = offset.saturating_add(limit).min(composite_counts.len());
    let scalar_pos = spec.scalar_group_pos;
    let secondary = spec.admission_spec.secondary_order();
    let cmp_entry = |(a_key, a_cnt): &(Vec<CompositeKeyVal>, i64),
                     (b_key, b_cnt): &(Vec<CompositeKeyVal>, i64)| {
        b_cnt
            .cmp(a_cnt)
            .then_with(|| match secondary {
                SecondaryScalarOrder::Asc { nulls_first } => {
                    a_key[scalar_pos].cmp_with_order(&b_key[scalar_pos], false, nulls_first)
                }
                SecondaryScalarOrder::Desc { nulls_first } => {
                    a_key[scalar_pos].cmp_with_order(&b_key[scalar_pos], true, nulls_first)
                }
                SecondaryScalarOrder::Unspecified => Ordering::Equal,
            })
            .then_with(|| a_key.cmp(b_key))
    };
    // Bounded in-place Top-K selection (`O(G)` average, zero merge-sort scratch
    // allocation) followed by sorting only the `end` winning entries.
    if end < composite_counts.len() {
        composite_counts.select_nth_unstable_by(end.saturating_sub(1), cmp_entry);
    }
    composite_counts[..end].sort_unstable_by(cmp_entry);

    let winners = &composite_counts[offset..end];
    let live_vec_bytes = pass2_reservation.reserved();
    let output_batch_bytes: usize = winners
        .iter()
        .map(|(keys, _)| {
            keys.len()
                .saturating_mul(std::mem::size_of::<i64>().saturating_add(16))
                .saturating_add(keys.iter().map(CompositeKeyVal::heap_bytes).sum::<usize>())
                .saturating_add(std::mem::size_of::<i64>())
        })
        .sum();
    pass2_reservation.sync_exact(live_vec_bytes.saturating_add(output_batch_bytes))?;

    let batch = emit_two_pass_batch(&spec, winners)?;
    drop(composite_counts);
    // Shrink reservation to the emitted Arrow batch's live buffers and hand it
    // to the output stream so the charge stays pinned until consumption.
    pass2_reservation.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, Some(pass2_reservation)))
}

/// Runs Pass 1 across all selected files, populating a typed
/// [`TwoPassAdmissionState`] and returning the finalized [`TypedAdmission`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode failure, or
/// memory pool exhaustion.
async fn run_pass1_admission(
    spec: &FusedTwoPassTopKSpec,
    files: &[(usize, PartitionedFile)],
    object_store: &Arc<dyn ObjectStore>,
    cancel: Option<&CancellationToken>,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<TypedAdmission> {
    enum Pass1State {
        Str(TwoPassAdmissionState<String>),
        Bytes(TwoPassAdmissionState<Vec<u8>>),
        Int64(TwoPassAdmissionState<i64>),
        UInt64(TwoPassAdmissionState<u64>),
        Bool(TwoPassAdmissionState<bool>),
    }

    let (scalar_scan_col, ref scalar_dt) = spec.group_scan_cols[spec.scalar_group_pos];
    let logical_dt = match scalar_dt {
        DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
        other => other,
    };

    let mut state = match logical_dt {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => {
            Pass1State::Str(TwoPassAdmissionState::new("FusedTwoPassTopK::pass1", pool))
        }
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => {
            Pass1State::Bytes(TwoPassAdmissionState::new("FusedTwoPassTopK::pass1", pool))
        }
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => {
            Pass1State::Int64(TwoPassAdmissionState::new("FusedTwoPassTopK::pass1", pool))
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            Pass1State::UInt64(TwoPassAdmissionState::new("FusedTwoPassTopK::pass1", pool))
        }
        DataType::Boolean => {
            Pass1State::Bool(TwoPassAdmissionState::new("FusedTwoPassTopK::pass1", pool))
        }
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported two-pass scalar key type: {other:?}"
            )));
        }
    };

    let vx_session = spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    for (group_idx, file) in files {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let open_fut = spec.vortex_source.open_scan_batches(
            Arc::clone(object_store),
            &spec.file_scan_config,
            *group_idx,
            file.clone(),
        )?;
        let mut batch_stream = match cancel {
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
            let next_item = match cancel {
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
            let Some(rb) = scan_batch_to_record_batch(scan_batch, &spec.raw_schema, &mut ctx)?
            else {
                continue;
            };
            let col = rb.column(scalar_scan_col);
            for row in 0..rb.num_rows() {
                let val = extract_composite_key_val(col.as_ref(), row)?;
                match (&mut state, val) {
                    (Pass1State::Str(s), CompositeKeyVal::Null) => s.record_null(),
                    (Pass1State::Str(s), CompositeKeyVal::Str(v)) => s.record_key(v)?,
                    (Pass1State::Bytes(s), CompositeKeyVal::Null) => s.record_null(),
                    (Pass1State::Bytes(s), CompositeKeyVal::Bytes(v)) => s.record_key(v)?,
                    (Pass1State::Int64(s), CompositeKeyVal::Null) => s.record_null(),
                    (Pass1State::Int64(s), CompositeKeyVal::Int64(v)) => s.record_key(v)?,
                    (Pass1State::UInt64(s), CompositeKeyVal::Null) => s.record_null(),
                    (Pass1State::UInt64(s), CompositeKeyVal::UInt64(v)) => s.record_key(v)?,
                    (Pass1State::Bool(s), CompositeKeyVal::Null) => s.record_null(),
                    (Pass1State::Bool(s), CompositeKeyVal::Bool(v)) => s.record_key(v)?,
                    _ => {
                        return Err(DataFusionError::Internal(
                            "two-pass scalar key value/state mismatch".to_owned(),
                        ));
                    }
                }
            }
        }
    }

    Ok(match state {
        Pass1State::Str(s) => {
            TypedAdmission::Str(s.select_candidates_for_spec(&spec.admission_spec)?)
        }
        Pass1State::Bytes(s) => {
            TypedAdmission::Bytes(s.select_candidates_for_spec(&spec.admission_spec)?)
        }
        Pass1State::Int64(s) => {
            TypedAdmission::Int64(s.select_candidates_for_spec(&spec.admission_spec)?)
        }
        Pass1State::UInt64(s) => {
            TypedAdmission::UInt64(s.select_candidates_for_spec(&spec.admission_spec)?)
        }
        Pass1State::Bool(s) => {
            TypedAdmission::Bool(s.select_candidates_for_spec(&spec.admission_spec)?)
        }
    })
}

/// Runs Pass 2 across all selected files, aggregating every row whose scalar
/// key is admitted by `admission` into its full composite group key and
/// returning the live [`FusedReservation`] alongside the collected entries.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode failure, or
/// memory pool exhaustion.
async fn run_pass2_composite_agg(
    spec: &FusedTwoPassTopKSpec,
    files: &[(usize, PartitionedFile)],
    object_store: &Arc<dyn ObjectStore>,
    cancel: Option<&CancellationToken>,
    pool: &Arc<dyn MemoryPool>,
    admission: &TypedAdmission,
) -> DataFusionResult<(Vec<(Vec<CompositeKeyVal>, i64)>, FusedReservation)> {
    let mut counts: HashMap<Vec<CompositeKeyVal>, i64> = HashMap::new();
    let mut key_heap_bytes: usize = 0;
    let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass2", pool);

    let (scalar_scan_col, _) = spec.group_scan_cols[spec.scalar_group_pos];
    let vx_session = spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    for (group_idx, file) in files {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let open_fut = spec.vortex_source.open_scan_batches(
            Arc::clone(object_store),
            &spec.file_scan_config,
            *group_idx,
            file.clone(),
        )?;
        let mut batch_stream = match cancel {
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
            let next_item = match cancel {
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
            let Some(rb) = scan_batch_to_record_batch(scan_batch, &spec.raw_schema, &mut ctx)?
            else {
                continue;
            };
            let scalar_col = rb.column(scalar_scan_col);
            let mut key_buf: Vec<CompositeKeyVal> = Vec::with_capacity(spec.group_scan_cols.len());
            let entry_bytes = std::mem::size_of::<(Vec<CompositeKeyVal>, i64)>().saturating_add(16);
            let probe_vec_bytes = spec
                .group_scan_cols
                .len()
                .saturating_mul(std::mem::size_of::<CompositeKeyVal>());
            // Pre-admit probe buffer + worst-case single-row string/binary
            // payload headroom ONCE per batch (instead of per row).
            let batch_probe_varlen: usize = spec
                .group_scan_cols
                .iter()
                .map(|&(scan_col, _)| rb.column(scan_col).get_array_memory_size())
                .sum();
            let batch_base_bytes = counts
                .capacity()
                .saturating_mul(entry_bytes)
                .saturating_add(key_heap_bytes);
            reservation.sync_exact(
                batch_base_bytes
                    .saturating_add(probe_vec_bytes)
                    .saturating_add(batch_probe_varlen),
            )?;
            for row in 0..rb.num_rows() {
                let scalar_val = extract_composite_key_val(scalar_col.as_ref(), row)?;
                if !admission.is_admitted(&scalar_val) {
                    continue;
                }
                key_buf.clear();
                for (pos, &(scan_col, _)) in spec.group_scan_cols.iter().enumerate() {
                    if pos == spec.scalar_group_pos {
                        key_buf.push(scalar_val.clone());
                    } else {
                        key_buf.push(extract_composite_key_val(
                            rb.column(scan_col).as_ref(),
                            row,
                        )?);
                    }
                }
                if let Some(cnt) = counts.get_mut(&key_buf) {
                    *cnt = cnt.saturating_add(1);
                } else {
                    let key = key_buf.clone();
                    let extra: usize = key
                        .capacity()
                        .saturating_mul(std::mem::size_of::<CompositeKeyVal>())
                        .saturating_add(key.iter().map(CompositeKeyVal::heap_bytes).sum());
                    let projected_capacity = if counts.len() == counts.capacity() {
                        counts.capacity().saturating_mul(2).max(4)
                    } else {
                        counts.capacity()
                    };
                    let projected_bytes = projected_capacity
                        .saturating_mul(entry_bytes)
                        .saturating_add(key_heap_bytes)
                        .saturating_add(extra);
                    reservation.sync_exact(projected_bytes)?;
                    key_heap_bytes = key_heap_bytes.saturating_add(extra);
                    counts.insert(key, 1);
                }
            }
            let live_table_bytes = counts
                .capacity()
                .saturating_mul(entry_bytes)
                .saturating_add(key_heap_bytes);
            reservation.sync_exact(live_table_bytes)?;
        }
    }

    let entry_bytes = std::mem::size_of::<(Vec<CompositeKeyVal>, i64)>().saturating_add(16);
    let table_bytes = counts
        .capacity()
        .saturating_mul(entry_bytes)
        .saturating_add(key_heap_bytes);
    let vec_bytes = counts
        .len()
        .saturating_mul(std::mem::size_of::<(Vec<CompositeKeyVal>, i64)>());
    // Fallibly reserve the output Vec backing buffer before draining `counts`.
    reservation.sync_exact(table_bytes.saturating_add(vec_bytes))?;

    let mut result = Vec::with_capacity(counts.len());
    result.extend(counts);
    // `counts` is now dropped; shrink reservation to the live Vec + key heap
    // bytes and return ownership to the caller through sorting and emission.
    let live_vec_bytes = result
        .capacity()
        .saturating_mul(std::mem::size_of::<(Vec<CompositeKeyVal>, i64)>())
        .saturating_add(key_heap_bytes);
    reservation.sync_exact(live_vec_bytes)?;
    Ok((result, reservation))
}

/// Extracts one [`CompositeKeyVal`] from `array` at `row`, unwrapping
/// dictionary encoding when present.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on unsupported Arrow data types or
/// invalid dictionary indices.
pub(super) fn extract_composite_key_val(
    array: &dyn Array,
    row: usize,
) -> DataFusionResult<CompositeKeyVal> {
    if let DataType::Dictionary(key_type, _) = array.data_type() {
        return extract_dict_composite_key_val(array, key_type, row);
    }
    if array.is_null(row) {
        return Ok(CompositeKeyVal::Null);
    }
    match array.data_type() {
        DataType::Utf8 => {
            let a = downcast_arr::<StringArray>(array)?;
            Ok(CompositeKeyVal::Str(a.value(row).to_owned()))
        }
        DataType::LargeUtf8 => {
            let a = downcast_arr::<LargeStringArray>(array)?;
            Ok(CompositeKeyVal::Str(a.value(row).to_owned()))
        }
        DataType::Utf8View => {
            let a = downcast_arr::<StringViewArray>(array)?;
            Ok(CompositeKeyVal::Str(a.value(row).to_owned()))
        }
        DataType::Binary => {
            let a = downcast_arr::<BinaryArray>(array)?;
            Ok(CompositeKeyVal::Bytes(a.value(row).to_vec()))
        }
        DataType::LargeBinary => {
            let a = downcast_arr::<LargeBinaryArray>(array)?;
            Ok(CompositeKeyVal::Bytes(a.value(row).to_vec()))
        }
        DataType::BinaryView => {
            let a = downcast_arr::<BinaryViewArray>(array)?;
            Ok(CompositeKeyVal::Bytes(a.value(row).to_vec()))
        }
        DataType::Boolean => {
            let a = downcast_arr::<BooleanArray>(array)?;
            Ok(CompositeKeyVal::Bool(a.value(row)))
        }
        DataType::Int8 => Ok(CompositeKeyVal::Int64(i64::from(
            downcast_arr::<Int8Array>(array)?.value(row),
        ))),
        DataType::Int16 => Ok(CompositeKeyVal::Int64(i64::from(
            downcast_arr::<Int16Array>(array)?.value(row),
        ))),
        DataType::Int32 => Ok(CompositeKeyVal::Int64(i64::from(
            downcast_arr::<Int32Array>(array)?.value(row),
        ))),
        DataType::Int64 => Ok(CompositeKeyVal::Int64(
            downcast_arr::<Int64Array>(array)?.value(row),
        )),
        DataType::Date32 => Ok(CompositeKeyVal::Int64(i64::from(
            downcast_arr::<Date32Array>(array)?.value(row),
        ))),
        DataType::Date64 => Ok(CompositeKeyVal::Int64(
            downcast_arr::<Date64Array>(array)?.value(row),
        )),
        DataType::Timestamp(unit, _) => {
            let v = match unit {
                TimeUnit::Second => downcast_arr::<TimestampSecondArray>(array)?.value(row),
                TimeUnit::Millisecond => {
                    downcast_arr::<TimestampMillisecondArray>(array)?.value(row)
                }
                TimeUnit::Microsecond => {
                    downcast_arr::<TimestampMicrosecondArray>(array)?.value(row)
                }
                TimeUnit::Nanosecond => downcast_arr::<TimestampNanosecondArray>(array)?.value(row),
            };
            Ok(CompositeKeyVal::Int64(v))
        }
        DataType::UInt8 => Ok(CompositeKeyVal::UInt64(u64::from(
            downcast_arr::<UInt8Array>(array)?.value(row),
        ))),
        DataType::UInt16 => Ok(CompositeKeyVal::UInt64(u64::from(
            downcast_arr::<UInt16Array>(array)?.value(row),
        ))),
        DataType::UInt32 => Ok(CompositeKeyVal::UInt64(u64::from(
            downcast_arr::<UInt32Array>(array)?.value(row),
        ))),
        DataType::UInt64 => Ok(CompositeKeyVal::UInt64(
            downcast_arr::<UInt64Array>(array)?.value(row),
        )),
        other => Err(DataFusionError::Execution(format!(
            "unsupported two-pass composite key type: {other:?}"
        ))),
    }
}

/// Resolves a dictionary-encoded array entry at `row` into a [`CompositeKeyVal`].
fn extract_dict_composite_key_val(
    array: &dyn Array,
    key_type: &DataType,
    row: usize,
) -> DataFusionResult<CompositeKeyVal> {
    fn resolve<K: ArrowDictionaryKeyType>(
        array: &dyn Array,
        row: usize,
    ) -> DataFusionResult<CompositeKeyVal>
    where
        K::Native: TryInto<usize>,
    {
        let dict = downcast_arr::<DictionaryArray<K>>(array)?;
        if dict.is_null(row) {
            return Ok(CompositeKeyVal::Null);
        }
        let idx =
            dict.keys().value(row).try_into().map_err(|_| {
                DataFusionError::Execution("negative dictionary key index".to_owned())
            })?;
        extract_composite_key_val(dict.values().as_ref(), idx)
    }

    match key_type {
        DataType::Int8 => resolve::<Int8Type>(array, row),
        DataType::Int16 => resolve::<Int16Type>(array, row),
        DataType::Int32 => resolve::<Int32Type>(array, row),
        DataType::Int64 => resolve::<Int64Type>(array, row),
        DataType::UInt8 => resolve::<UInt8Type>(array, row),
        DataType::UInt16 => resolve::<UInt16Type>(array, row),
        DataType::UInt32 => resolve::<UInt32Type>(array, row),
        DataType::UInt64 => resolve::<UInt64Type>(array, row),
        other => Err(DataFusionError::Execution(format!(
            "unsupported dictionary key type: {other:?}"
        ))),
    }
}

/// Downcasts `array` to concrete type `T`, returning an internal error on mismatch.
fn downcast_arr<T: 'static>(array: &dyn Array) -> DataFusionResult<&T> {
    array.as_any().downcast_ref::<T>().ok_or_else(|| {
        DataFusionError::Internal(format!(
            "Arrow array downcast mismatch for {:?}",
            array.data_type()
        ))
    })
}

/// Emits the final sorted and sliced Top-K [`RecordBatch`] matching
/// `spec.output_schema`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if array encoding or batch construction fails.
fn emit_two_pass_batch(
    spec: &FusedTwoPassTopKSpec,
    winners: &[(Vec<CompositeKeyVal>, i64)],
) -> DataFusionResult<RecordBatch> {
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(spec.output_col_map.len());
    for (out_idx, mapping) in spec.output_col_map.iter().enumerate() {
        let out_dt = spec.output_schema.field(out_idx).data_type();
        let col: ArrayRef = match mapping {
            TwoPassOutputCol::CountStar => {
                let vals: Vec<i64> = winners.iter().map(|(_, cnt)| *cnt).collect();
                Arc::new(Int64Array::from(vals))
            }
            TwoPassOutputCol::GroupCol(pos) => emit_key_column(out_dt, winners, *pos)?,
        };
        columns.push(col);
    }
    RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Encodes group key column `pos` from `winners` into an Arrow array of `dt`.
pub(super) fn emit_key_column(
    dt: &DataType,
    winners: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
) -> DataFusionResult<ArrayRef> {
    match dt {
        DataType::Utf8 => {
            let mut b = StringBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Str(s) => b.append_value(s),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Utf8 value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let mut b = LargeStringBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Str(s) => b.append_value(s),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched LargeUtf8 value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let mut b = StringViewBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Str(s) => b.append_value(s),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Utf8View value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let mut b = BinaryBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Bytes(v) => b.append_value(v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Binary value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let mut b = LargeBinaryBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Bytes(v) => b.append_value(v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched LargeBinary value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let mut b = BinaryViewBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Bytes(v) => b.append_value(v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched BinaryView value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Boolean => {
            let mut b = BooleanBuilder::new();
            for (k, _) in winners {
                match &k[pos] {
                    CompositeKeyVal::Bool(v) => b.append_value(*v),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched Boolean value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int8 => {
            let vals: Vec<Option<i8>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => {
                        Ok(Some(i8::try_from(v).map_err(|_| {
                            DataFusionError::Internal("i8 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Int8 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int8Array::from(vals)))
        }
        DataType::Int16 => {
            let vals: Vec<Option<i16>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => {
                        Ok(Some(i16::try_from(v).map_err(|_| {
                            DataFusionError::Internal("i16 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Int16 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int16Array::from(vals)))
        }
        DataType::Int32 => {
            let vals: Vec<Option<i32>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => {
                        Ok(Some(i32::try_from(v).map_err(|_| {
                            DataFusionError::Internal("i32 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Int32 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int32Array::from(vals)))
        }
        DataType::Int64 => {
            let vals: Vec<Option<i64>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => Ok(Some(v)),
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Int64 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int64Array::from(vals)))
        }
        DataType::Date32 => {
            let vals: Vec<Option<i32>> =
                winners
                    .iter()
                    .map(|(k, _)| match k[pos] {
                        CompositeKeyVal::Int64(v) => Ok(Some(i32::try_from(v).map_err(|_| {
                            DataFusionError::Internal("Date32 overflow".to_owned())
                        })?)),
                        CompositeKeyVal::Null => Ok(None),
                        ref other => Err(DataFusionError::Internal(format!(
                            "mismatched Date32 value: {other:?}"
                        ))),
                    })
                    .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Date32Array::from(vals)))
        }
        DataType::Date64 => {
            let vals: Vec<Option<i64>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => Ok(Some(v)),
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Date64 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Date64Array::from(vals)))
        }
        DataType::Timestamp(unit, tz) => {
            let vals: Vec<Option<i64>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::Int64(v) => Ok(Some(v)),
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched Timestamp value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            let arr: ArrayRef = match unit {
                TimeUnit::Second => {
                    Arc::new(TimestampSecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Millisecond => {
                    Arc::new(TimestampMillisecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Microsecond => {
                    Arc::new(TimestampMicrosecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
                TimeUnit::Nanosecond => {
                    Arc::new(TimestampNanosecondArray::from(vals).with_timezone_opt(tz.clone()))
                }
            };
            Ok(arr)
        }
        DataType::UInt8 => {
            let vals: Vec<Option<u8>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::UInt64(v) => {
                        Ok(Some(u8::try_from(v).map_err(|_| {
                            DataFusionError::Internal("u8 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched UInt8 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt8Array::from(vals)))
        }
        DataType::UInt16 => {
            let vals: Vec<Option<u16>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::UInt64(v) => {
                        Ok(Some(u16::try_from(v).map_err(|_| {
                            DataFusionError::Internal("u16 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched UInt16 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt16Array::from(vals)))
        }
        DataType::UInt32 => {
            let vals: Vec<Option<u32>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::UInt64(v) => {
                        Ok(Some(u32::try_from(v).map_err(|_| {
                            DataFusionError::Internal("u32 overflow".to_owned())
                        })?))
                    }
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched UInt32 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt32Array::from(vals)))
        }
        DataType::UInt64 => {
            let vals: Vec<Option<u64>> = winners
                .iter()
                .map(|(k, _)| match k[pos] {
                    CompositeKeyVal::UInt64(v) => Ok(Some(v)),
                    CompositeKeyVal::Null => Ok(None),
                    ref other => Err(DataFusionError::Internal(format!(
                        "mismatched UInt64 value: {other:?}"
                    ))),
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt64Array::from(vals)))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted two-pass key type: {other:?}"
        ))),
    }
}
