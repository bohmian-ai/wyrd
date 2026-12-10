//! [`FusedTwoPassTopKExec`] and [`TwoPassDeclinedMarkerExec`]: physical
//! execution operators for Journey 3.5 restricted two-pass grouped Top-K
//! (`GROUP BY scalar, composite ORDER BY COUNT(*) DESC [, scalar ASC|DESC]
//! LIMIT K [OFFSET O]`).
//!
//! When complete-domain coverage, soundness preconditions, and profitability
//! (`second_read_pays`) are proven by [`TwoPassAdmissionSpec`] and
//! [`super::admission::select_profitable_scalar_key`], [`FusedTwoPassTopKExec`]
//! runs:
//! 1. **Pass 1 (`twopass_bare`)**: strict scalar-column-only projected parallel
//!    scan across [`MorselScheduler`] + `tokio::task::JoinSet` workers over
//!    [`PreparedPrimitive`] tiles (zero Arrow `RecordBatch` conversion on
//!    prepared tiles, failing closed if projection narrowing fails), collapsing
//!    consecutive equal scalar runs in a register into a 1-bit duplicate set
//!    (no full `u64` frequency table) and producing a compact open-addressed
//!    [`CompactAdmitSet`].
//! 2. **Pass 2**: parallel scan across [`MorselScheduler`] + `JoinSet` workers
//!    that probes [`CompactAdmitSet`] on the raw scalar column BEFORE decoding
//!    composite columns, applies Vortex `take` selection on mixed spans so ONLY
//!    surviving rows are decoded into Arrow strings, aggregates survivors into
//!    a compact [`CompositeGroupTable`] (`FlatTagTable` + [`StringArena`] with
//!    borrowed probes and chunked pre-admission), merges worker tables reusing
//!    cached hashes and scratch buffers, and selects the bounded Top-K via
//!    [`StreamingTopK`].
//!
//! When a grouped Top-K shape declines two-pass admission (split-worker
//! `Partial` mode, `HAVING`, non-count primary sort, or unprofitable shape),
//! [`TwoPassDeclinedMarkerExec`] emits `two_pass_declined = 1` when work
//! diagnostics are enabled and delegates unchanged to the ordinary plan.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::fmt::{self, Debug, Formatter};
use std::future::Future;
use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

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
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::physical_plan::{FileScanConfig, FileSource};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
use datafusion::physical_expr::{EquivalenceProperties, LexOrdering};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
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
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Chunked, Extension, PrimitiveArray, Slice, StructArray};
use vortex::array::validity::Validity;
use vortex::array::{
    ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _, VortexSessionExecute as _,
};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{
    FL_CHUNK_SIZE, FastLanesChunkUnpack, PreparedPrimitive, PrimitiveTileScratch, TileValidity,
};
use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};
use vortex_datafusion::{VortexScanBatch, VortexSource};

use super::admission::{
    CompactAdmitSet, FlatBoolAdmitSet, FlatBytesAdmitSet, FlatU64AdmitSet, SecondaryScalarOrder,
    TWO_PASS_ADMITTED_KEYS_METRIC, TWO_PASS_DECLINED_METRIC, TWO_PASS_ELIMINATED_ROWS_METRIC,
    TwoPassAdmissionSpec, estimate_flat_tag_table_bytes, mix_u64,
};
use super::aggregate::update::{SignedTileInt, UnsignedTileInt};
use super::keys::strings::{
    BYTE_HASHER_SEED, HashedStringKey, INLINE_STR_MAX, NULL_KEY_HASH, StringArena,
};
use super::memory::FusedReservation;
use super::top_k::{BorrowedSortVal, StreamingTopK, TopKSortCol, TopKSpec};
use super::work_diagnostics_enabled;
use crate::oracle::vortex_engine::agg_state::{AccSlot, AggKind};
use crate::oracle::vortex_engine::german_str::StrStore;
use crate::oracle::vortex_engine::morsel::{Morsel, MorselScheduler};

/// Metric name recording Pass-1 projected column count (always `1` because
/// scalar-only projection fails closed) when work diagnostics are enabled.
const TWO_PASS_PASS1_PROJECTED_COLS_METRIC: &str = "two_pass_pass1_projected_columns";

/// Metric name recording prepared primitive tiles consumed in Pass 1 when work
/// diagnostics are enabled.
const TWO_PASS_PASS1_PREPARED_TILES_METRIC: &str = "two_pass_pass1_prepared_tiles";

/// Metric name recording Arrow fallback batches/spans in Pass 1 when work
/// diagnostics are enabled.
const TWO_PASS_PASS1_ARROW_FALLBACKS_METRIC: &str = "two_pass_pass1_arrow_fallbacks";

/// Metric name recording Pass-2 rows rejected on the scalar column BEFORE
/// decoding composite string columns when work diagnostics are enabled.
const TWO_PASS_PASS2_REJECTED_BEFORE_DECODE_METRIC: &str =
    "two_pass_pass2_rows_rejected_before_string_decode";

/// Metric name recording exact composite rows decoded into Arrow in Pass 2
/// when work diagnostics are enabled.
const TWO_PASS_PASS2_DECODED_COMPOSITE_ROWS_METRIC: &str = "two_pass_pass2_decoded_composite_rows";

/// Metric name recording peak concurrent in-flight workers overlapping inside
/// Pass 1 / Pass 2 when work diagnostics are enabled.
const TWO_PASS_PEAK_CONCURRENT_WORKERS_METRIC: &str = "two_pass_peak_concurrent_workers";

/// Optional work-diagnostic counters allocated ONLY when
/// [`work_diagnostics_enabled`] is `true`.
#[derive(Clone)]
struct TwoPassDiagCounters {
    admitted_keys: datafusion::physical_plan::metrics::Count,
    eliminated_rows: datafusion::physical_plan::metrics::Count,
    pass1_projected_columns: datafusion::physical_plan::metrics::Count,
    pass1_prepared_tiles: datafusion::physical_plan::metrics::Count,
    pass1_arrow_fallbacks: datafusion::physical_plan::metrics::Count,
    pass2_rejected_before_decode: datafusion::physical_plan::metrics::Count,
    pass2_decoded_composite_rows: datafusion::physical_plan::metrics::Count,
    peak_concurrent_workers_metric: datafusion::physical_plan::metrics::Count,
    in_flight_workers: Arc<AtomicUsize>,
    peak_concurrent_workers: Arc<AtomicUsize>,
}

impl TwoPassDiagCounters {
    /// RAII guard incrementing `in_flight_workers` and recording the high-water
    /// peak concurrent overlap while a worker is actively processing morsels.
    fn enter_worker(&self) -> WorkerOverlapGuard {
        let now = self
            .in_flight_workers
            .fetch_add(1, AtomicOrdering::AcqRel)
            .saturating_add(1);
        let mut prev = self.peak_concurrent_workers.load(AtomicOrdering::Acquire);
        while now > prev {
            match self.peak_concurrent_workers.compare_exchange_weak(
                prev,
                now,
                AtomicOrdering::AcqRel,
                AtomicOrdering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => prev = actual,
            }
        }
        WorkerOverlapGuard {
            in_flight: Arc::clone(&self.in_flight_workers),
        }
    }

    /// Publishes the recorded high-water peak concurrent worker overlap into
    /// the DataFusion counter metric.
    fn publish_peak_overlap(&self) {
        let peak = self.peak_concurrent_workers.load(AtomicOrdering::Acquire);
        if peak > 0 {
            self.peak_concurrent_workers_metric.add(peak);
        }
    }
}

/// RAII guard decrementing the active-worker overlap gauge on drop.
struct WorkerOverlapGuard {
    in_flight: Arc<AtomicUsize>,
}

impl Drop for WorkerOverlapGuard {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, AtomicOrdering::AcqRel);
    }
}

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
                diag_metrics: Option<TwoPassDiagCounters>,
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
        let diag_metrics = work_diagnostics_enabled().then(|| TwoPassDiagCounters {
            admitted_keys: MetricBuilder::new(&self.metrics)
                .counter(TWO_PASS_ADMITTED_KEYS_METRIC, partition),
            eliminated_rows: MetricBuilder::new(&self.metrics)
                .counter(TWO_PASS_ELIMINATED_ROWS_METRIC, partition),
            pass1_projected_columns: MetricBuilder::new(&self.metrics)
                .counter(TWO_PASS_PASS1_PROJECTED_COLS_METRIC, partition),
            pass1_prepared_tiles: MetricBuilder::new(&self.metrics)
                .counter(TWO_PASS_PASS1_PREPARED_TILES_METRIC, partition),
            pass1_arrow_fallbacks: MetricBuilder::new(&self.metrics)
                .counter(TWO_PASS_PASS1_ARROW_FALLBACKS_METRIC, partition),
            pass2_rejected_before_decode: MetricBuilder::new(&self.metrics)
                .counter(TWO_PASS_PASS2_REJECTED_BEFORE_DECODE_METRIC, partition),
            pass2_decoded_composite_rows: MetricBuilder::new(&self.metrics)
                .counter(TWO_PASS_PASS2_DECODED_COMPOSITE_ROWS_METRIC, partition),
            peak_concurrent_workers_metric: MetricBuilder::new(&self.metrics)
                .counter(TWO_PASS_PEAK_CONCURRENT_WORKERS_METRIC, partition),
            in_flight_workers: Arc::new(AtomicUsize::new(0)),
            peak_concurrent_workers: Arc::new(AtomicUsize::new(0)),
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

/// Owned typed key value retained for sibling fused operators (such as
/// `unordered_limit_exec`).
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

/// Logical key family used by Pass-1 `twopass_bare` and Pass-2 compact tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarKeyFamily {
    /// Signed integer / Date / Timestamp stored as `i64`.
    I64,
    /// Unsigned integer stored as `u64`.
    U64,
    /// Boolean stored as `bool`.
    Bool,
    /// UTF-8 / binary stored via [`HashedStringKey`] + [`StringArena`].
    Bytes,
}

impl ScalarKeyFamily {
    /// Maps an Arrow [`DataType`] (unwrapping dictionary encoding) to its
    /// [`ScalarKeyFamily`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if `dt` is unsupported.
    fn from_data_type(dt: &DataType) -> DataFusionResult<Self> {
        let logical = match dt {
            DataType::Dictionary(_, val_dt) => val_dt.as_ref(),
            other => other,
        };
        match logical {
            DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView => Ok(Self::Bytes),
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _) => Ok(Self::I64),
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
                Ok(Self::U64)
            }
            DataType::Boolean => Ok(Self::Bool),
            other => Err(DataFusionError::Execution(format!(
                "unsupported two-pass scalar key type: {other:?}"
            ))),
        }
    }
}

/// Builds a strict Pass-1 scalar-column-only narrowed `(VortexSource, FileScanConfig)`
/// so Pass 1 never reads or decodes composite string columns.
///
/// Fails closed if projection pushdown cannot narrow to the single scalar
/// column — never silently falls back to the full projection.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `VortexSource::try_pushdown_projection`
/// fails or declines the 1-column scalar projection.
fn build_pass1_scalar_scan(
    spec: &FusedTwoPassTopKSpec,
    scalar_scan_col: usize,
    cancel: Option<CancellationToken>,
    pool: &Arc<dyn MemoryPool>,
) -> DataFusionResult<(Arc<VortexSource>, FileScanConfig)> {
    let field = spec.raw_schema.field(scalar_scan_col);
    let narrow_proj = ProjectionExprs::from(vec![ProjectionExpr::new(
        Arc::new(Column::new(field.name(), scalar_scan_col)),
        field.name().clone(),
    )]);
    let pushed = spec
        .vortex_source
        .try_pushdown_projection(&narrow_proj)?
        .ok_or_else(|| {
            DataFusionError::Execution(
                "two-pass Pass 1 failed to narrow VortexSource projection to scalar column"
                    .to_owned(),
            )
        })?;
    let narrow_vx = pushed.downcast_ref::<VortexSource>().ok_or_else(|| {
        DataFusionError::Internal(
            "two-pass Pass 1 projection pushdown returned non-VortexSource".to_owned(),
        )
    })?;
    let pass1_source = Arc::new(narrow_vx.clone());
    crate::oracle::vortex_scan::bind_source_attempt_context(
        &pass1_source,
        cancel,
        Some(Arc::clone(pool)),
    );
    let mut pass1_config = spec.file_scan_config.clone();
    pass1_config.file_source = Arc::clone(&pass1_source) as Arc<dyn FileSource>;
    Ok((pass1_source, pass1_config))
}

/// Shared coordinator worker lifecycle: pops up to `target_partitions` seed
/// morsels BEFORE spawning (`W = seeds.len()`, strictly bounded by actual
/// morsels), runs workers on a [`JoinSet`], merges completed worker states, and
/// aborts AND drains all remaining sibling tasks on any error, panic, or
/// cancellation so sibling [`FusedReservation`]s drop before returning.
///
/// # Errors
///
/// Returns the first worker, panic, cancellation, or merge [`DataFusionError`]
/// after aborting and draining all sibling tasks.
async fn run_parallel_morsel_workers<Res, SpawnFn, Fut, MergeFn>(
    file_scan_config: &FileScanConfig,
    target_partitions: usize,
    mut spawn_worker: SpawnFn,
    mut merge_state: MergeFn,
) -> DataFusionResult<Option<Res>>
where
    Res: Send + 'static,
    SpawnFn: FnMut(usize, Morsel, Arc<MorselScheduler>) -> Fut,
    Fut: Future<Output = DataFusionResult<Res>> + Send + 'static,
    MergeFn: FnMut(&mut Res, Res) -> DataFusionResult<()>,
{
    let max_workers = target_partitions.max(1);
    let scheduler = Arc::new(MorselScheduler::new(file_scan_config, max_workers));

    // Pop up to `max_workers` initial seed morsels BEFORE spawning so worker
    // width `W = seeds.len()` is exact (zero idle workers, zero seed-steal race).
    let mut seeds = Vec::with_capacity(max_workers);
    for _ in 0..max_workers {
        let Some(m) = scheduler.pop_pilot() else {
            break;
        };
        seeds.push(m);
    }
    if seeds.is_empty() {
        return Ok(None);
    }

    let mut join_set: JoinSet<DataFusionResult<Res>> = JoinSet::new();
    for (worker_idx, seed) in seeds.into_iter().enumerate() {
        let fut = spawn_worker(worker_idx, seed, Arc::clone(&scheduler));
        join_set.spawn(fut);
    }

    let mut merged: Option<Res> = None;
    let mut first_err: Option<DataFusionError> = None;
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(worker_state)) => {
                if first_err.is_some() {
                    drop(worker_state);
                    continue;
                }
                match &mut merged {
                    None => merged = Some(worker_state),
                    Some(dst) => {
                        if let Err(err) = merge_state(dst, worker_state) {
                            first_err = Some(err);
                            join_set.abort_all();
                        }
                    }
                }
            }
            Ok(Err(err)) => {
                if first_err.is_none() {
                    first_err = Some(err);
                    join_set.abort_all();
                }
            }
            Err(join_err) => {
                if first_err.is_none() {
                    first_err = Some(DataFusionError::Execution(format!(
                        "two-pass worker panicked: {join_err}"
                    )));
                    join_set.abort_all();
                }
            }
        }
    }

    if let Some(err) = first_err {
        drop(merged);
        return Err(err);
    }
    Ok(merged)
}

/// Executes Pass 1 (parallel scalar-only `twopass_bare` + compact `AdmitSet`)
/// and Pass 2 (parallel scalar-probe-first survivor-only `CompositeGroupTable`
/// + production [`StreamingTopK`] bounded selection).
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, projection-narrowing error,
/// scan/decode error, memory exhaustion, or Arrow batch construction failure.
async fn execute_two_pass_top_k(
    spec: Arc<FusedTwoPassTopKSpec>,
    context: Arc<TaskContext>,
    diag_metrics: Option<TwoPassDiagCounters>,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    if spec.admission_spec.limit() == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    let has_any_file = spec
        .file_scan_config
        .file_groups
        .iter()
        .any(|g| !g.files().is_empty());
    if !has_any_file {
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

    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;
    let target_partitions = context.session_config().target_partitions().max(1);

    // Pass 1: strict scalar-column-only parallel `twopass_bare` admission.
    let admission = Arc::new(
        run_pass1_parallel(
            &spec,
            &object_store,
            attempt_cancel.clone(),
            &pool,
            target_partitions,
            diag_metrics.as_ref(),
        )
        .await?,
    );

    if let Some(diag) = &diag_metrics {
        diag.admitted_keys.add(admission.admitted_key_count());
        diag.eliminated_rows
            .add(usize::try_from(admission.eliminated_rows()).unwrap_or(usize::MAX));
    }

    if admission.admitted_key_count() == 0 {
        if let Some(diag) = &diag_metrics {
            diag.publish_peak_overlap();
        }
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    // Pass 2: parallel scalar-probe-first composite aggregation over admitted
    // scalar keys only while keeping `admission` (and its Pass-1 reservation)
    // live throughout Pass 2.
    let mut table = run_pass2_parallel(
        Arc::clone(&spec),
        Arc::clone(&object_store),
        attempt_cancel,
        &pool,
        Arc::clone(&admission),
        target_partitions,
        diag_metrics.as_ref(),
    )
    .await?;

    if let Some(diag) = &diag_metrics {
        diag.publish_peak_overlap();
    }

    // Pass 2 is complete; drop the Pass-1 candidate set and release its
    // reservation before running bounded Top-K selection.
    drop(admission);

    let offset = spec.admission_spec.offset();
    let limit = spec.admission_spec.limit();
    if offset >= table.len() || limit == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    let retention = offset.saturating_add(limit).min(table.len());
    let num_key_cols = spec.group_scan_cols.len();
    let aggs = [AggKind::CountStar];
    let mut sort_cols = Vec::with_capacity(2);
    sort_cols.push(TopKSortCol {
        output_col: num_key_cols,
        descending: true,
        nulls_first: false,
    });
    match spec.admission_spec.secondary_order() {
        SecondaryScalarOrder::Asc { nulls_first } => {
            sort_cols.push(TopKSortCol {
                output_col: spec.scalar_group_pos,
                descending: false,
                nulls_first,
            });
        }
        SecondaryScalarOrder::Desc { nulls_first } => {
            sort_cols.push(TopKSortCol {
                output_col: spec.scalar_group_pos,
                descending: true,
                nulls_first,
            });
        }
        SecondaryScalarOrder::Unspecified => {}
    }

    let topk_spec = TopKSpec {
        limit: retention,
        sort_cols,
    };
    let base_bytes = table.allocated_bytes();
    let mut topk = StreamingTopK::<usize>::try_new(
        &topk_spec,
        num_key_cols,
        &aggs,
        &mut table.reservation,
        base_bytes,
    )?;
    let empty_store = StrStore::new(&[], &[]);
    let scalar_pos = spec.scalar_group_pos;
    let mut inline_buf = [0u8; INLINE_STR_MAX];

    for slot in 0..table.len() {
        let count = table.counts[slot];
        let acc_slots = [AccSlot { lo: count, hi: 0 }];
        let scalar_val =
            borrowed_col_sort_val(&table.cols[scalar_pos], &table.arena, slot, &mut inline_buf);
        topk.push_candidate(
            slot,
            &acc_slots,
            |_| scalar_val,
            &empty_store,
            &mut table.reservation,
            base_bytes,
        )?;
    }

    let (winning_slots, winning_acc) = topk.finish(&mut table.reservation, base_bytes)?;
    if offset >= winning_slots.len() {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }
    let slice_slots = &winning_slots[offset..];
    let slice_counts = &winning_acc[offset..];

    let output_est = table.estimate_emit_bytes(slice_slots);
    let live_bytes = table.reservation.reserved().max(table.allocated_bytes());
    table
        .reservation
        .sync_exact(live_bytes.saturating_add(output_est))?;

    let batch = emit_compact_two_pass_batch(&spec, &table, slice_slots, slice_counts)?;
    drop(winning_slots);
    drop(winning_acc);
    let mut output_reservation = table.into_reservation();
    output_reservation.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, Some(output_reservation)))
}

// ============================================================================
// Pass 1: Parallel scalar-only `twopass_bare` (1-bit duplicate bitset)
// ============================================================================

/// Compact 1-bit-per-key duplicate tracker (`seen_once` = 0, `seen_twice+` = 1)
/// avoiding an 8-byte `u64` frequency table in Pass 1 (`twopass_bare`).
#[derive(Default)]
struct DupBitset {
    words: Vec<u64>,
}

impl DupBitset {
    /// Ensures bit `slot` is addressable and sets it to `is_dup`.
    #[inline]
    fn push_bit(&mut self, slot: usize, is_dup: bool) {
        let word_idx = slot >> 6;
        if word_idx >= self.words.len() {
            self.words.resize(word_idx + 1, 0);
        }
        if is_dup {
            self.words[word_idx] |= 1_u64 << (slot & 63);
        }
    }

    /// Marks `slot` as seen at least twice (`duplicate = true`).
    #[inline]
    fn mark_dup(&mut self, slot: usize) {
        self.words[slot >> 6] |= 1_u64 << (slot & 63);
    }

    /// Returns `true` when `slot` has been observed at least twice.
    #[inline]
    fn is_dup(&self, slot: usize) -> bool {
        let word_idx = slot >> 6;
        word_idx < self.words.len() && (self.words[word_idx] & (1_u64 << (slot & 63))) != 0
    }

    /// Returns bytes currently allocated by this bitset.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.words.capacity().saturating_mul(size_of::<u64>())
    }

    /// Estimates backing bytes required for `cap` keys.
    #[inline]
    fn estimate_bytes(cap: usize) -> usize {
        cap.div_ceil(64).saturating_mul(size_of::<u64>())
    }
}

/// Compact bare Pass-1 primitive duplicate set (`i64` or `u64`) storing only
/// distinct keys plus a 1-bit duplicate flag per key (zero `u64` counts).
struct Pass1PrimBare<T: Copy + Eq> {
    table: FlatTagTable<u32>,
    keys: Vec<T>,
    dup_bits: DupBitset,
    has_null: bool,
    reservation: FusedReservation,
}

impl<T: Copy + Eq> Pass1PrimBare<T> {
    /// Creates an empty bare Pass-1 primitive set governed by `pool`.
    fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            dup_bits: DupBitset::default(),
            has_null: false,
            reservation: FusedReservation::new("FusedTwoPassTopK::pass1", pool),
        }
    }

    /// Returns live allocated bytes held by this bare Pass-1 set.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(self.keys.capacity().saturating_mul(size_of::<T>()))
            .saturating_add(self.dup_bits.allocated_bytes())
    }

    /// Pre-admits projected growth (including coexisting old + new buffers
    /// during table/vector reallocation) before inserting a new distinct key.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses the projected capacity growth.
    fn reserve_for_insert(&mut self) -> DataFusionResult<()> {
        let next_len = self.keys.len().saturating_add(1);
        let vec_growing = next_len > self.keys.capacity();
        let projected_cap = if vec_growing {
            self.keys.capacity().saturating_mul(2).max(16)
        } else {
            self.keys.capacity()
        };
        let cur_table = self.table.allocation_size();
        let next_table = estimate_flat_tag_table_bytes(next_len);
        let table_est = if next_table > cur_table {
            cur_table.saturating_add(next_table)
        } else {
            cur_table
        };
        let keys_est = if vec_growing {
            self.keys
                .capacity()
                .saturating_add(projected_cap)
                .saturating_mul(size_of::<T>())
        } else {
            projected_cap.saturating_mul(size_of::<T>())
        };
        let projected = table_est
            .saturating_add(keys_est)
            .saturating_add(DupBitset::estimate_bytes(projected_cap));
        self.reservation.sync(projected)
    }

    /// Records a collapsed run of `val` (`is_dup = run_len >= 2`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new
    /// distinct key exceeds the memory pool.
    fn record_run(
        &mut self,
        val: T,
        is_dup: bool,
        hash_fn: impl Fn(T) -> u64,
    ) -> DataFusionResult<()> {
        let h = hash_fn(val);
        if let Some(&slot) = self.table.find(h, |&s| self.keys[s as usize] == val) {
            self.dup_bits.mark_dup(slot as usize);
            return Ok(());
        }
        self.reserve_for_insert()?;
        let slot = self.keys.len();
        let next_idx = u32::try_from(slot).expect("pass1 keys fit in u32");
        self.keys.push(val);
        self.dup_bits.push_bit(slot, is_dup);
        let keys_ref = &self.keys;
        self.table
            .insert_unique(h, next_idx, |&s| hash_fn(keys_ref[s as usize]));
        Ok(())
    }

    /// Records that at least one `NULL` scalar key was observed.
    #[inline]
    fn record_null(&mut self) {
        self.has_null = true;
    }

    /// Merges another worker's bare Pass-1 primitive set into `self`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if merging exceeds the
    /// memory pool.
    fn merge_from(&mut self, other: Self, hash_fn: impl Fn(T) -> u64) -> DataFusionResult<()> {
        self.has_null |= other.has_null;
        for (idx, &val) in other.keys.iter().enumerate() {
            self.record_run(val, other.dup_bits.is_dup(idx), &hash_fn)?;
        }
        Ok(())
    }
}

/// Compact bare Pass-1 string/binary duplicate set backed by
/// [`HashedStringKey`], [`StringArena`], and 1-bit [`DupBitset`].
struct Pass1BytesBare {
    table: FlatTagTable<u32>,
    keys: Vec<HashedStringKey>,
    dup_bits: DupBitset,
    arena: StringArena,
    hasher: LocalByteHasher,
    has_null: bool,
    reservation: FusedReservation,
}

impl Pass1BytesBare {
    /// Creates an empty bare Pass-1 bytes set governed by `pool`.
    fn new(pool: &Arc<dyn MemoryPool>) -> Self {
        Self {
            table: FlatTagTable::new(),
            keys: Vec::new(),
            dup_bits: DupBitset::default(),
            arena: StringArena::default(),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            has_null: false,
            reservation: FusedReservation::new("FusedTwoPassTopK::pass1", pool),
        }
    }

    /// Returns live allocated bytes held by this bare Pass-1 bytes set.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.table
            .allocation_size()
            .saturating_add(
                self.keys
                    .capacity()
                    .saturating_mul(size_of::<HashedStringKey>()),
            )
            .saturating_add(self.dup_bits.allocated_bytes())
            .saturating_add(self.arena.allocated_bytes())
    }

    /// Pre-admits projected growth (including coexisting old + new buffers
    /// during table/vector/arena reallocation) before inserting a new key.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses the projected capacity growth.
    fn reserve_for_insert(&mut self, extra_arena_bytes: usize) -> DataFusionResult<()> {
        let next_len = self.keys.len().saturating_add(1);
        let vec_growing = next_len > self.keys.capacity();
        let projected_cap = if vec_growing {
            self.keys.capacity().saturating_mul(2).max(16)
        } else {
            self.keys.capacity()
        };
        let cur_table = self.table.allocation_size();
        let next_table = estimate_flat_tag_table_bytes(next_len);
        let table_est = if next_table > cur_table {
            cur_table.saturating_add(next_table)
        } else {
            cur_table
        };
        let keys_est = if vec_growing {
            self.keys
                .capacity()
                .saturating_add(projected_cap)
                .saturating_mul(size_of::<HashedStringKey>())
        } else {
            projected_cap.saturating_mul(size_of::<HashedStringKey>())
        };
        let cur_arena = self.arena.allocated_bytes();
        let arena_projected = if extra_arena_bytes == 0 {
            cur_arena
        } else {
            cur_arena.saturating_add(
                cur_arena
                    .saturating_add(extra_arena_bytes)
                    .next_power_of_two(),
            )
        };
        let projected = table_est
            .saturating_add(keys_est)
            .saturating_add(DupBitset::estimate_bytes(projected_cap))
            .saturating_add(arena_projected);
        self.reservation.sync(projected)
    }

    /// Records one observation of borrowed `bytes` and returns its dense slot.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new
    /// distinct key exceeds the memory pool.
    fn record_bytes(&mut self, bytes: &[u8]) -> DataFusionResult<usize> {
        let h = HashedStringKey::hash_bytes(bytes, &self.hasher);
        if let Some(&slot) = self.table.find(h, |&s| {
            let k = self.keys[s as usize];
            k.hash() == h && k.eq_raw_bytes(bytes, &self.arena)
        }) {
            let idx = slot as usize;
            self.dup_bits.mark_dup(idx);
            return Ok(idx);
        }
        let extra = if bytes.len() > INLINE_STR_MAX {
            bytes.len()
        } else {
            0
        };
        self.reserve_for_insert(extra)?;
        let k = HashedStringKey::from_bytes(bytes, &mut self.arena, &self.hasher);
        let slot = self.keys.len();
        let idx = u32::try_from(slot).expect("pass1 bytes keys fit in u32");
        self.keys.push(k);
        self.dup_bits.push_bit(slot, false);
        let keys_ref = &self.keys;
        self.table
            .insert_unique(h, idx, |&s| keys_ref[s as usize].hash());
        Ok(slot)
    }

    /// Marks `slot` as duplicate (used when run-collapsing consecutive equal
    /// string slices).
    #[inline]
    fn mark_slot_dup(&mut self, slot: usize) {
        self.dup_bits.mark_dup(slot);
    }

    /// Records that at least one `NULL` scalar key was observed.
    #[inline]
    fn record_null(&mut self) {
        self.has_null = true;
    }

    /// Merges another worker's bare Pass-1 bytes set into `self` reusing cached
    /// hashes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if merging exceeds the
    /// memory pool.
    fn merge_from(&mut self, other: Self) -> DataFusionResult<()> {
        self.has_null |= other.has_null;
        let mut inline_buf = [0u8; INLINE_STR_MAX];
        for (src_slot, &k) in other.keys.iter().enumerate() {
            let bytes = k.as_bytes(&other.arena, &mut inline_buf);
            let h = k.hash();
            if let Some(&slot) = self.table.find(h, |&s| {
                let existing = self.keys[s as usize];
                existing.hash() == h && existing.eq_raw_bytes(bytes, &self.arena)
            }) {
                self.dup_bits.mark_dup(slot as usize);
                continue;
            }
            let extra = if bytes.len() > INLINE_STR_MAX {
                bytes.len()
            } else {
                0
            };
            self.reserve_for_insert(extra)?;
            let new_k = HashedStringKey::from_bytes(bytes, &mut self.arena, &self.hasher);
            let dst_slot = self.keys.len();
            let idx = u32::try_from(dst_slot).expect("pass1 merged keys fit in u32");
            self.keys.push(new_k);
            self.dup_bits
                .push_bit(dst_slot, other.dup_bits.is_dup(src_slot));
            let keys_ref = &self.keys;
            self.table
                .insert_unique(h, idx, |&s| keys_ref[s as usize].hash());
        }
        Ok(())
    }
}

/// Per-worker bare Pass-1 state specialized by [`ScalarKeyFamily`].
enum Pass1WorkerState {
    I64(Pass1PrimBare<i64>),
    U64(Pass1PrimBare<u64>),
    Bool {
        /// `0` = unseen, `1` = seen once, `2` = seen at least twice.
        false_state: u8,
        /// `0` = unseen, `1` = seen once, `2` = seen at least twice.
        true_state: u8,
        has_null: bool,
        reservation: FusedReservation,
    },
    Bytes(Pass1BytesBare),
}

impl Pass1WorkerState {
    /// Creates an empty per-worker bare Pass-1 state for `family`.
    fn new(family: ScalarKeyFamily, pool: &Arc<dyn MemoryPool>) -> Self {
        match family {
            ScalarKeyFamily::I64 => Self::I64(Pass1PrimBare::new(pool)),
            ScalarKeyFamily::U64 => Self::U64(Pass1PrimBare::new(pool)),
            ScalarKeyFamily::Bool => Self::Bool {
                false_state: 0,
                true_state: 0,
                has_null: false,
                reservation: FusedReservation::new("FusedTwoPassTopK::pass1", pool),
            },
            ScalarKeyFamily::Bytes => Self::Bytes(Pass1BytesBare::new(pool)),
        }
    }

    /// Merges `other` into `self`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory exhaustion or
    /// [`DataFusionError::Internal`] on family mismatch.
    fn merge_from(&mut self, other: Self) -> DataFusionResult<()> {
        match (self, other) {
            (Self::I64(dst), Self::I64(src)) => dst.merge_from(src, |v| mix_u64(v.cast_unsigned())),
            (Self::U64(dst), Self::U64(src)) => dst.merge_from(src, mix_u64),
            (
                Self::Bool {
                    false_state: df,
                    true_state: dt,
                    has_null: dn,
                    ..
                },
                Self::Bool {
                    false_state: sf,
                    true_state: st,
                    has_null: sn,
                    ..
                },
            ) => {
                *df = df.saturating_add(sf).min(2);
                *dt = dt.saturating_add(st).min(2);
                *dn |= sn;
                Ok(())
            }
            (Self::Bytes(dst), Self::Bytes(src)) => dst.merge_from(src),
            _ => Err(DataFusionError::Internal(
                "Pass-1 worker state family mismatch".to_owned(),
            )),
        }
    }

    /// Finalizes the merged bare Pass-1 state into a compact
    /// [`CompactAdmitSet`], pre-admitting all temporary selection buffers and
    /// coexisting source/destination storage BEFORE allocation, and shrinking
    /// the reservation ONLY AFTER source buffers drop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses temporary selection or candidate-set storage.
    fn finalize(self, spec: &TwoPassAdmissionSpec) -> DataFusionResult<CompactAdmitSet> {
        let retention_bound = spec.limit().saturating_add(spec.offset());
        let order = spec.secondary_order();

        match self {
            Self::I64(mut tbl) => {
                let (admitted_keys, eliminated_rows) = select_bare_prim_candidates(&mut tbl, spec)?;
                let admit_null = tbl.has_null;
                let reservation = tbl.reservation;
                drop(tbl.table);
                drop(tbl.keys);
                drop(tbl.dup_bits);
                let raw_keys: Vec<u64> =
                    admitted_keys.into_iter().map(i64::cast_unsigned).collect();
                let set = FlatU64AdmitSet::try_from_keys(
                    raw_keys,
                    admit_null,
                    eliminated_rows,
                    reservation,
                )?;
                Ok(CompactAdmitSet::I64(set))
            }
            Self::U64(mut tbl) => {
                let (admitted_keys, eliminated_rows) = select_bare_prim_candidates(&mut tbl, spec)?;
                let admit_null = tbl.has_null;
                let reservation = tbl.reservation;
                drop(tbl.table);
                drop(tbl.keys);
                drop(tbl.dup_bits);
                let set = FlatU64AdmitSet::try_from_keys(
                    admitted_keys,
                    admit_null,
                    eliminated_rows,
                    reservation,
                )?;
                Ok(CompactAdmitSet::U64(set))
            }
            Self::Bool {
                false_state,
                true_state,
                has_null,
                reservation,
            } => {
                let mut admit_false = false_state >= 2;
                let mut admit_true = true_state >= 2;
                let mut singletons = Vec::new();
                if false_state == 1 {
                    singletons.push(false);
                }
                if true_state == 1 {
                    singletons.push(true);
                }
                let singleton_count = singletons.len();
                if matches!(order, SecondaryScalarOrder::Desc { .. }) {
                    singletons.reverse();
                }
                let mut admitted_singletons = 0usize;
                for b in singletons.into_iter().take(retention_bound) {
                    if b {
                        admit_true = true;
                    } else {
                        admit_false = true;
                    }
                    admitted_singletons += 1;
                }
                let eliminated_rows = (singleton_count - admitted_singletons) as u64;
                Ok(CompactAdmitSet::Bool(FlatBoolAdmitSet::new(
                    admit_false,
                    admit_true,
                    has_null,
                    eliminated_rows,
                    reservation,
                )))
            }
            Self::Bytes(mut tbl) => {
                let mut repeated_count = 0usize;
                let mut singleton_count = 0usize;
                for idx in 0..tbl.keys.len() {
                    if tbl.dup_bits.is_dup(idx) {
                        repeated_count += 1;
                    } else {
                        singleton_count += 1;
                    }
                }
                let heap_cap = retention_bound.min(singleton_count);
                let base_bytes = tbl.allocated_bytes();
                let total_selected = repeated_count.saturating_add(heap_cap);
                let sel_bytes = singleton_count
                    .saturating_mul(size_of::<usize>())
                    .saturating_add(total_selected.saturating_mul(size_of::<HashedStringKey>()));
                // Pre-admit selection index buffer + selected key buffer BEFORE allocating.
                tbl.reservation
                    .sync_exact(base_bytes.saturating_add(sel_bytes))?;

                let mut singleton_indices = Vec::with_capacity(singleton_count);
                let mut selected_keys = Vec::with_capacity(total_selected);
                for (idx, &k) in tbl.keys.iter().enumerate() {
                    if tbl.dup_bits.is_dup(idx) {
                        selected_keys.push(k);
                    } else {
                        singleton_indices.push(idx);
                    }
                }
                let selected_singletons = select_top_bytes_singletons(
                    &mut singleton_indices,
                    &tbl.keys,
                    &tbl.arena,
                    heap_cap,
                    order,
                );
                let admitted_singletons = selected_singletons.len();
                for &idx in selected_singletons {
                    selected_keys.push(tbl.keys[idx]);
                }
                let eliminated_rows = (singleton_count - admitted_singletons) as u64;
                drop(singleton_indices);
                drop(tbl.table);
                drop(tbl.keys);
                drop(tbl.dup_bits);

                let set = FlatBytesAdmitSet::try_from_owned_keys(
                    selected_keys,
                    tbl.arena,
                    tbl.has_null,
                    eliminated_rows,
                    tbl.reservation,
                )?;
                Ok(CompactAdmitSet::Bytes(set))
            }
        }
    }
}

/// Selects all repeated primitive keys (`dup_bits == true`) plus the top
/// `retention_bound` singletons in `order` directly from bare Pass-1 state,
/// pre-admitting all temporary selection buffers before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool cannot
/// admit the selection heap and output key vector.
fn select_bare_prim_candidates<T: Copy + Ord>(
    tbl: &mut Pass1PrimBare<T>,
    spec: &TwoPassAdmissionSpec,
) -> DataFusionResult<(Vec<T>, u64)> {
    let retention_bound = spec.limit().saturating_add(spec.offset());
    let order = spec.secondary_order();
    let base_bytes = tbl.allocated_bytes();
    let mut repeated_count = 0usize;
    let mut singleton_count = 0usize;
    for idx in 0..tbl.keys.len() {
        if tbl.dup_bits.is_dup(idx) {
            repeated_count += 1;
        } else {
            singleton_count += 1;
        }
    }
    let heap_cap = retention_bound.min(singleton_count);
    let total_admitted = repeated_count.saturating_add(heap_cap);
    let temp_bytes = heap_cap
        .saturating_add(total_admitted)
        .saturating_mul(size_of::<T>());
    tbl.reservation
        .sync_exact(base_bytes.saturating_add(temp_bytes))?;

    let mut out = Vec::with_capacity(total_admitted);
    for (idx, &k) in tbl.keys.iter().enumerate() {
        if tbl.dup_bits.is_dup(idx) {
            out.push(k);
        }
    }

    if heap_cap > 0 {
        match order {
            SecondaryScalarOrder::Asc { .. } | SecondaryScalarOrder::Unspecified => {
                let mut smallest: BinaryHeap<T> = BinaryHeap::with_capacity(heap_cap);
                for (idx, &k) in tbl.keys.iter().enumerate() {
                    if !tbl.dup_bits.is_dup(idx) {
                        if smallest.len() < heap_cap {
                            smallest.push(k);
                        } else if let Some(&worst) = smallest.peek()
                            && k < worst
                        {
                            let _ = smallest.pop();
                            smallest.push(k);
                        }
                    }
                }
                out.extend(smallest);
            }
            SecondaryScalarOrder::Desc { .. } => {
                let mut largest: BinaryHeap<Reverse<T>> = BinaryHeap::with_capacity(heap_cap);
                for (idx, &k) in tbl.keys.iter().enumerate() {
                    if !tbl.dup_bits.is_dup(idx) {
                        if largest.len() < heap_cap {
                            largest.push(Reverse(k));
                        } else if let Some(&Reverse(worst)) = largest.peek()
                            && k > worst
                        {
                            let _ = largest.pop();
                            largest.push(Reverse(k));
                        }
                    }
                }
                out.extend(largest.into_iter().map(|Reverse(k)| k));
            }
        }
    }

    // Exact eliminated rows: every repeated key and NULL is admitted, so only
    // non-admitted singletons (each appearing exactly once) are eliminated.
    let eliminated_rows = (singleton_count - heap_cap) as u64;
    Ok((out, eliminated_rows))
}

/// Selects the top `cap` singleton byte-key indices in place in exact `order`.
fn select_top_bytes_singletons<'a>(
    singleton_indices: &'a mut [usize],
    keys: &[HashedStringKey],
    arena: &StringArena,
    cap: usize,
    order: SecondaryScalarOrder,
) -> &'a [usize] {
    if cap == 0 || singleton_indices.is_empty() {
        return &[];
    }
    let cmp_idx = |&a: &usize, &b: &usize| -> Ordering {
        let mut buf_a = [0u8; INLINE_STR_MAX];
        let mut buf_b = [0u8; INLINE_STR_MAX];
        let ba = keys[a].as_bytes(arena, &mut buf_a);
        let bb = keys[b].as_bytes(arena, &mut buf_b);
        match order {
            SecondaryScalarOrder::Asc { .. } | SecondaryScalarOrder::Unspecified => ba.cmp(bb),
            SecondaryScalarOrder::Desc { .. } => bb.cmp(ba),
        }
    };
    let take = cap.min(singleton_indices.len());
    if take < singleton_indices.len() {
        singleton_indices.select_nth_unstable_by(take.saturating_sub(1), cmp_idx);
    }
    &singleton_indices[..take]
}

/// Reusable per-worker primitive tile scratch for Pass 1 and Pass 2.
#[derive(Default)]
struct ScalarTileScratch {
    i8: Option<Box<PrimitiveTileScratch<i8>>>,
    i16: Option<Box<PrimitiveTileScratch<i16>>>,
    i32: Option<Box<PrimitiveTileScratch<i32>>>,
    i64: Option<Box<PrimitiveTileScratch<i64>>>,
    u8: Option<Box<PrimitiveTileScratch<u8>>>,
    u16: Option<Box<PrimitiveTileScratch<u16>>>,
    u32: Option<Box<PrimitiveTileScratch<u32>>>,
    u64: Option<Box<PrimitiveTileScratch<u64>>>,
}

/// Shared immutable configuration for Pass-1 parallel workers.
struct Pass1WorkerConfig {
    source: Arc<VortexSource>,
    config: Arc<FileScanConfig>,
    object_store: Arc<dyn ObjectStore>,
    family: ScalarKeyFamily,
    cancel: Option<CancellationToken>,
    pool: Arc<dyn MemoryPool>,
    diag: Option<TwoPassDiagCounters>,
}

/// Mutable per-worker state passed through Pass-1 span decoding.
struct Pass1SpanCtx<'a> {
    state: &'a mut Pass1WorkerState,
    scratch: &'a mut ScalarTileScratch,
    ctx: &'a mut ExecutionCtx,
    cancel: Option<&'a CancellationToken>,
    diag: Option<&'a TwoPassDiagCounters>,
}

/// Runs Pass 1 in parallel across [`MorselScheduler`] + `JoinSet` workers with
/// strict scalar-column-only projection and prepared-tile run-collapsing.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if scalar projection narrowing fails, a worker
/// fails or is cancelled, or memory reservation is exhausted.
async fn run_pass1_parallel(
    spec: &FusedTwoPassTopKSpec,
    object_store: &Arc<dyn ObjectStore>,
    cancel: Option<CancellationToken>,
    pool: &Arc<dyn MemoryPool>,
    target_partitions: usize,
    diag: Option<&TwoPassDiagCounters>,
) -> DataFusionResult<CompactAdmitSet> {
    let (scalar_scan_col, ref scalar_dt) = spec.group_scan_cols[spec.scalar_group_pos];
    let family = ScalarKeyFamily::from_data_type(scalar_dt)?;

    let (pass1_source, pass1_config) =
        build_pass1_scalar_scan(spec, scalar_scan_col, cancel.clone(), pool)?;
    if let Some(d) = diag {
        d.pass1_projected_columns.add(1);
    }

    let shared = Arc::new(Pass1WorkerConfig {
        source: pass1_source,
        config: Arc::new(pass1_config),
        object_store: Arc::clone(object_store),
        family,
        cancel,
        pool: Arc::clone(pool),
        diag: diag.cloned(),
    });

    let merged = run_parallel_morsel_workers(
        &shared.config,
        target_partitions,
        |worker_idx, seed, scheduler| {
            let cfg = Arc::clone(&shared);
            async move { run_pass1_worker(worker_idx, seed, scheduler, cfg).await }
        },
        Pass1WorkerState::merge_from,
    )
    .await?;

    let final_state = merged.unwrap_or_else(|| Pass1WorkerState::new(family, pool));
    final_state.finalize(&spec.admission_spec)
}

/// Executes one Pass-1 worker starting from `seed` and draining remaining
/// morsels from `scheduler`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, or memory
/// exhaustion.
async fn run_pass1_worker(
    worker_idx: usize,
    seed: Morsel,
    scheduler: Arc<MorselScheduler>,
    cfg: Arc<Pass1WorkerConfig>,
) -> DataFusionResult<Pass1WorkerState> {
    let _overlap_guard = cfg.diag.as_ref().map(TwoPassDiagCounters::enter_worker);
    let mut state = Pass1WorkerState::new(cfg.family, &cfg.pool);
    // Pre-admit the maximum 1,024-element prepared tile scratch buffer (8 KiB)
    // before entering the scan loop so Pass-1 scratch stays charged until exit.
    let mut scratch_res = FusedReservation::new("FusedTwoPassTopKExec::pass1_scratch", &cfg.pool);
    scratch_res.sync_exact(size_of::<[i64; 1024]>())?;
    let mut scratch = ScalarTileScratch::default();
    let vx_session = cfg.source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let mut next_morsel = Some(seed);
    while let Some(morsel) = next_morsel {
        if cfg
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let open_fut = cfg.source.open_scan_batches(
            Arc::clone(&cfg.object_store),
            &cfg.config,
            morsel.group_idx,
            morsel.file,
        )?;
        let mut batch_stream = match &cfg.cancel {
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
            let next_item = match &cfg.cancel {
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
            let mut span_ctx = Pass1SpanCtx {
                state: &mut state,
                scratch: &mut scratch,
                ctx: &mut ctx,
                cancel: cfg.cancel.as_ref(),
                diag: cfg.diag.as_ref(),
            };
            consume_pass1_scan_batch(scan_batch, &mut span_ctx)?;
        }
        next_morsel = scheduler.next_for_worker(worker_idx);
    }

    Ok(state)
}

/// Consumes one scalar-projected [`VortexScanBatch`] into `span_ctx.state`,
/// using [`PreparedPrimitive`] zero-Arrow tiles for primitive scalar keys and
/// recording Arrow fallbacks on every non-prepared batch/span.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn consume_pass1_scan_batch(
    batch: VortexScanBatch,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<()> {
    match batch {
        VortexScanBatch::Arrow(rb) => {
            if rb.num_rows() == 0 {
                return Ok(());
            }
            if let Some(d) = span_ctx.diag {
                d.pass1_arrow_fallbacks.add(1);
            }
            ingest_pass1_arrow_array(rb.column(0).as_ref(), None, span_ctx.state)
        }
        VortexScanBatch::Vortex(chunk) => {
            if chunk.is_empty() {
                return Ok(());
            }
            let mut outer_spans = Vec::new();
            peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_spans);
            let mut col_spans = Vec::new();
            for (leaf, base_off, base_len, _) in outer_spans {
                if base_len == 0 {
                    continue;
                }
                check_cancelled(span_ctx.cancel)?;
                let struct_arr = leaf
                    .execute::<StructArray>(span_ctx.ctx)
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
                col_spans.clear();
                peel_chunked_and_slice(
                    struct_arr.unmasked_field(0),
                    base_off,
                    base_len,
                    0,
                    &mut col_spans,
                );
                for &(ref col_leaf, span_off, span_len, local_start) in &col_spans {
                    if span_len == 0 {
                        continue;
                    }
                    check_cancelled(span_ctx.cancel)?;
                    let span_ancestor = if local_start == 0 && span_len == base_len {
                        base_ancestor.clone()
                    } else {
                        slice_validity(&base_ancestor, local_start, span_len)?
                    };
                    consume_pass1_column_span(
                        col_leaf.clone(),
                        span_off,
                        span_len,
                        span_ancestor,
                        span_ctx,
                    )?;
                }
            }
            Ok(())
        }
    }
}

/// Consumes one peeled Vortex column span in Pass 1, preferring
/// [`PreparedPrimitive`] zero-Arrow tiles when supported.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn consume_pass1_column_span(
    col_leaf: VortexArrayRef,
    span_off: usize,
    span_len: usize,
    ancestor: Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<()> {
    let unwrapped = unwrap_prim_extension(unwrap_shared(col_leaf));
    let sliced = if span_off == 0 && span_len == unwrapped.len() {
        unwrapped
    } else {
        unwrapped
            .slice(span_off..span_off + span_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };

    if let DType::Primitive(ptype, _) = sliced.dtype() {
        let consumed = match (ptype, &mut *span_ctx.state) {
            (PType::I8, Pass1WorkerState::I64(tbl)) => {
                let buf = span_ctx.scratch.i8.get_or_insert_with(Box::default);
                try_pass1_prepared_signed::<i8>(
                    &sliced,
                    &ancestor,
                    tbl,
                    buf,
                    span_ctx.ctx,
                    span_ctx.cancel,
                    span_ctx.diag,
                )?
            }
            (PType::I16, Pass1WorkerState::I64(tbl)) => {
                let buf = span_ctx.scratch.i16.get_or_insert_with(Box::default);
                try_pass1_prepared_signed::<i16>(
                    &sliced,
                    &ancestor,
                    tbl,
                    buf,
                    span_ctx.ctx,
                    span_ctx.cancel,
                    span_ctx.diag,
                )?
            }
            (PType::I32, Pass1WorkerState::I64(tbl)) => {
                let buf = span_ctx.scratch.i32.get_or_insert_with(Box::default);
                try_pass1_prepared_signed::<i32>(
                    &sliced,
                    &ancestor,
                    tbl,
                    buf,
                    span_ctx.ctx,
                    span_ctx.cancel,
                    span_ctx.diag,
                )?
            }
            (PType::I64, Pass1WorkerState::I64(tbl)) => {
                let buf = span_ctx.scratch.i64.get_or_insert_with(Box::default);
                try_pass1_prepared_signed::<i64>(
                    &sliced,
                    &ancestor,
                    tbl,
                    buf,
                    span_ctx.ctx,
                    span_ctx.cancel,
                    span_ctx.diag,
                )?
            }
            (PType::U8, Pass1WorkerState::U64(tbl)) => {
                let buf = span_ctx.scratch.u8.get_or_insert_with(Box::default);
                try_pass1_prepared_unsigned::<u8>(
                    &sliced,
                    &ancestor,
                    tbl,
                    buf,
                    span_ctx.ctx,
                    span_ctx.cancel,
                    span_ctx.diag,
                )?
            }
            (PType::U16, Pass1WorkerState::U64(tbl)) => {
                let buf = span_ctx.scratch.u16.get_or_insert_with(Box::default);
                try_pass1_prepared_unsigned::<u16>(
                    &sliced,
                    &ancestor,
                    tbl,
                    buf,
                    span_ctx.ctx,
                    span_ctx.cancel,
                    span_ctx.diag,
                )?
            }
            (PType::U32, Pass1WorkerState::U64(tbl)) => {
                let buf = span_ctx.scratch.u32.get_or_insert_with(Box::default);
                try_pass1_prepared_unsigned::<u32>(
                    &sliced,
                    &ancestor,
                    tbl,
                    buf,
                    span_ctx.ctx,
                    span_ctx.cancel,
                    span_ctx.diag,
                )?
            }
            (PType::U64, Pass1WorkerState::U64(tbl)) => {
                let buf = span_ctx.scratch.u64.get_or_insert_with(Box::default);
                try_pass1_prepared_unsigned::<u64>(
                    &sliced,
                    &ancestor,
                    tbl,
                    buf,
                    span_ctx.ctx,
                    span_ctx.cancel,
                    span_ctx.diag,
                )?
            }
            _ => false,
        };
        if consumed {
            return Ok(());
        }
    }

    // Single-column Arrow fallback (strings, booleans, or unsupported primitive encodings).
    if let Some(d) = span_ctx.diag {
        d.pass1_arrow_fallbacks.add(1);
    }
    let arrow_arr = sliced
        .execute_arrow(None, span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let ancestor_mask = match &ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(span_len, span_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    ingest_pass1_arrow_array(arrow_arr.as_ref(), ancestor_mask.as_ref(), span_ctx.state)
}

/// Prepared-tile Pass-1 bare run-collapsing ingestion for signed integer columns.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_prepared_signed<T: FastLanesChunkUnpack + SignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    tbl: &mut Pass1PrimBare<i64>,
    scratch: &mut PrimitiveTileScratch<T>,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
    diag: Option<&TwoPassDiagCounters>,
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0usize;
    let mut prev: Option<i64> = None;
    let mut run_dup = false;
    let hash_i64 = |v: i64| mix_u64(v.cast_unsigned());

    while row < len {
        check_cancelled(cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, scratch)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        if let Some(d) = diag {
            d.pass1_prepared_tiles.add(1);
        }
        match tile.validity {
            TileValidity::AllNull => {
                if let Some(p) = prev.take() {
                    tbl.record_run(p, run_dup, hash_i64)?;
                    run_dup = false;
                }
                if !tile.values.is_empty() {
                    tbl.record_null();
                }
            }
            TileValidity::AllValid => {
                for &raw in tile.values {
                    let v = raw.into_i64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            tbl.record_run(p, run_dup, hash_i64)?;
                        }
                        prev = Some(v);
                        run_dup = false;
                    }
                }
            }
            TileValidity::Mask(mask) => {
                for (&raw, &is_valid) in tile.values.iter().zip(mask.iter()) {
                    if !is_valid {
                        if let Some(p) = prev.take() {
                            tbl.record_run(p, run_dup, hash_i64)?;
                            run_dup = false;
                        }
                        tbl.record_null();
                        continue;
                    }
                    let v = raw.into_i64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            tbl.record_run(p, run_dup, hash_i64)?;
                        }
                        prev = Some(v);
                        run_dup = false;
                    }
                }
            }
        }
        row = end;
    }
    if let Some(p) = prev {
        tbl.record_run(p, run_dup, hash_i64)?;
    }
    Ok(true)
}

/// Prepared-tile Pass-1 bare run-collapsing ingestion for unsigned integer
/// columns.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_prepared_unsigned<T: FastLanesChunkUnpack + UnsignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    tbl: &mut Pass1PrimBare<u64>,
    scratch: &mut PrimitiveTileScratch<T>,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
    diag: Option<&TwoPassDiagCounters>,
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0usize;
    let mut prev: Option<u64> = None;
    let mut run_dup = false;

    while row < len {
        check_cancelled(cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, scratch)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        if let Some(d) = diag {
            d.pass1_prepared_tiles.add(1);
        }
        match tile.validity {
            TileValidity::AllNull => {
                if let Some(p) = prev.take() {
                    tbl.record_run(p, run_dup, mix_u64)?;
                    run_dup = false;
                }
                if !tile.values.is_empty() {
                    tbl.record_null();
                }
            }
            TileValidity::AllValid => {
                for &raw in tile.values {
                    let v = raw.into_u64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            tbl.record_run(p, run_dup, mix_u64)?;
                        }
                        prev = Some(v);
                        run_dup = false;
                    }
                }
            }
            TileValidity::Mask(mask) => {
                for (&raw, &is_valid) in tile.values.iter().zip(mask.iter()) {
                    if !is_valid {
                        if let Some(p) = prev.take() {
                            tbl.record_run(p, run_dup, mix_u64)?;
                            run_dup = false;
                        }
                        tbl.record_null();
                        continue;
                    }
                    let v = raw.into_u64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            tbl.record_run(p, run_dup, mix_u64)?;
                        }
                        prev = Some(v);
                        run_dup = false;
                    }
                }
            }
        }
        row = end;
    }
    if let Some(p) = prev {
        tbl.record_run(p, run_dup, mix_u64)?;
    }
    Ok(true)
}

/// Ingests one Arrow scalar column into bare Pass 1 with borrowed probes and
/// consecutive-run collapsing (zero per-row `String` or `CompositeKeyVal`
/// allocation).
///
/// # Errors
///
/// Returns a [`DataFusionError`] on unsupported Arrow type, state mismatch, or
/// memory exhaustion.
fn ingest_pass1_arrow_array(
    array: &dyn Array,
    ancestor_mask: Option<&vortex::mask::Mask>,
    state: &mut Pass1WorkerState,
) -> DataFusionResult<()> {
    let len = array.len();
    match state {
        Pass1WorkerState::I64(tbl) => {
            let hash_i64 = |v: i64| mix_u64(v.cast_unsigned());
            let mut prev: Option<i64> = None;
            let mut run_dup = false;
            for row in 0..len {
                if !ancestor_is_valid(ancestor_mask, row) {
                    if let Some(p) = prev.take() {
                        tbl.record_run(p, run_dup, hash_i64)?;
                        run_dup = false;
                    }
                    tbl.record_null();
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => {
                        if let Some(p) = prev.take() {
                            tbl.record_run(p, run_dup, hash_i64)?;
                            run_dup = false;
                        }
                        tbl.record_null();
                    }
                    BorrowedKeyVal::Int64(v) => {
                        if prev == Some(v) {
                            run_dup = true;
                        } else {
                            if let Some(p) = prev {
                                tbl.record_run(p, run_dup, hash_i64)?;
                            }
                            prev = Some(v);
                            run_dup = false;
                        }
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "Pass-1 I64 state received {other:?}"
                        )));
                    }
                }
            }
            if let Some(p) = prev {
                tbl.record_run(p, run_dup, hash_i64)?;
            }
            Ok(())
        }
        Pass1WorkerState::U64(tbl) => {
            let mut prev: Option<u64> = None;
            let mut run_dup = false;
            for row in 0..len {
                if !ancestor_is_valid(ancestor_mask, row) {
                    if let Some(p) = prev.take() {
                        tbl.record_run(p, run_dup, mix_u64)?;
                        run_dup = false;
                    }
                    tbl.record_null();
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => {
                        if let Some(p) = prev.take() {
                            tbl.record_run(p, run_dup, mix_u64)?;
                            run_dup = false;
                        }
                        tbl.record_null();
                    }
                    BorrowedKeyVal::UInt64(v) => {
                        if prev == Some(v) {
                            run_dup = true;
                        } else {
                            if let Some(p) = prev {
                                tbl.record_run(p, run_dup, mix_u64)?;
                            }
                            prev = Some(v);
                            run_dup = false;
                        }
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "Pass-1 U64 state received {other:?}"
                        )));
                    }
                }
            }
            if let Some(p) = prev {
                tbl.record_run(p, run_dup, mix_u64)?;
            }
            Ok(())
        }
        Pass1WorkerState::Bool {
            false_state,
            true_state,
            has_null,
            ..
        } => {
            for row in 0..len {
                if !ancestor_is_valid(ancestor_mask, row) {
                    *has_null = true;
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => *has_null = true,
                    BorrowedKeyVal::Bool(b) => {
                        if b {
                            *true_state = true_state.saturating_add(1).min(2);
                        } else {
                            *false_state = false_state.saturating_add(1).min(2);
                        }
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "Pass-1 Bool state received {other:?}"
                        )));
                    }
                }
            }
            Ok(())
        }
        Pass1WorkerState::Bytes(tbl) => {
            let mut last_slot: Option<usize> = None;
            let mut last_bytes: Option<&[u8]> = None;
            for row in 0..len {
                if !ancestor_is_valid(ancestor_mask, row) {
                    last_slot = None;
                    last_bytes = None;
                    tbl.record_null();
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => {
                        last_slot = None;
                        last_bytes = None;
                        tbl.record_null();
                    }
                    BorrowedKeyVal::Bytes(b) => {
                        if let (Some(slot), Some(prev_b)) = (last_slot, last_bytes)
                            && prev_b == b
                        {
                            tbl.mark_slot_dup(slot);
                            continue;
                        }
                        let slot = tbl.record_bytes(b)?;
                        last_slot = Some(slot);
                        last_bytes = Some(b);
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "Pass-1 Bytes state received {other:?}"
                        )));
                    }
                }
            }
            Ok(())
        }
    }
}

// ============================================================================
// Pass 2: Parallel scalar-probe-first survivor-only + compact CompositeGroupTable
// ============================================================================

/// Zero-allocation borrowed scalar or composite column value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BorrowedKeyVal<'a> {
    Null,
    Bool(bool),
    Int64(i64),
    UInt64(u64),
    Bytes(&'a [u8]),
}

/// Columnar storage for one key column inside [`CompositeGroupTable`].
enum CompactKeyCol {
    Int64(Vec<Option<i64>>),
    UInt64(Vec<Option<u64>>),
    Bool(Vec<Option<bool>>),
    Bytes(Vec<Option<HashedStringKey>>),
}

impl CompactKeyCol {
    /// Creates an empty column store for `family`.
    fn new(family: ScalarKeyFamily) -> Self {
        match family {
            ScalarKeyFamily::I64 => Self::Int64(Vec::new()),
            ScalarKeyFamily::U64 => Self::UInt64(Vec::new()),
            ScalarKeyFamily::Bool => Self::Bool(Vec::new()),
            ScalarKeyFamily::Bytes => Self::Bytes(Vec::new()),
        }
    }

    /// Returns bytes currently allocated by this column's backing `Vec`.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Int64(v) => v.capacity().saturating_mul(size_of::<Option<i64>>()),
            Self::UInt64(v) => v.capacity().saturating_mul(size_of::<Option<u64>>()),
            Self::Bool(v) => v.capacity().saturating_mul(size_of::<Option<bool>>()),
            Self::Bytes(v) => v
                .capacity()
                .saturating_mul(size_of::<Option<HashedStringKey>>()),
        }
    }

    /// Per-slot element byte size.
    #[inline]
    const fn elem_bytes(&self) -> usize {
        match self {
            Self::Int64(_) => size_of::<Option<i64>>(),
            Self::UInt64(_) => size_of::<Option<u64>>(),
            Self::Bool(_) => size_of::<Option<bool>>(),
            Self::Bytes(_) => size_of::<Option<HashedStringKey>>(),
        }
    }

    /// Checks whether stored `slot` equals borrowed `val`.
    #[inline]
    fn eq_val(&self, slot: usize, val: BorrowedKeyVal<'_>, arena: &StringArena) -> bool {
        match (self, val) {
            (Self::Int64(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::Int64(v), BorrowedKeyVal::Int64(x)) => v[slot] == Some(x),
            (Self::UInt64(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::UInt64(v), BorrowedKeyVal::UInt64(x)) => v[slot] == Some(x),
            (Self::Bool(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::Bool(v), BorrowedKeyVal::Bool(x)) => v[slot] == Some(x),
            (Self::Bytes(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::Bytes(v), BorrowedKeyVal::Bytes(b)) => {
                v[slot].is_some_and(|k| k.eq_raw_bytes(b, arena))
            }
            _ => false,
        }
    }

    /// Compares stored `dst_slot` in `self` against `src_slot` in `other`
    /// without allocating any probe buffer.
    #[inline]
    fn eq_from_other(
        &self,
        dst_slot: usize,
        dst_arena: &StringArena,
        other: &Self,
        src_slot: usize,
        src_arena: &StringArena,
    ) -> bool {
        match (self, other) {
            (Self::Int64(a), Self::Int64(b)) => a[dst_slot] == b[src_slot],
            (Self::UInt64(a), Self::UInt64(b)) => a[dst_slot] == b[src_slot],
            (Self::Bool(a), Self::Bool(b)) => a[dst_slot] == b[src_slot],
            (Self::Bytes(a), Self::Bytes(b)) => match (a[dst_slot], b[src_slot]) {
                (None, None) => true,
                (Some(ka), Some(kb)) => {
                    if ka.hash() != kb.hash() {
                        return false;
                    }
                    let mut buf = [0u8; INLINE_STR_MAX];
                    ka.eq_raw_bytes(kb.as_bytes(src_arena, &mut buf), dst_arena)
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Returns extra arena bytes required to copy `src_slot` from `other`.
    #[inline]
    fn extra_arena_bytes_at(&self, slot: usize, arena: &StringArena) -> usize {
        match self {
            Self::Bytes(v) => v[slot].map_or(0, |k| {
                let mut buf = [0u8; INLINE_STR_MAX];
                let len = k.as_bytes(arena, &mut buf).len();
                if len > INLINE_STR_MAX { len } else { 0 }
            }),
            Self::Int64(_) | Self::UInt64(_) | Self::Bool(_) => 0,
        }
    }

    /// Pushes `src_slot` from `other` into `self`, copying out-of-line bytes
    /// into `dst_arena` only when needed.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on column type mismatch.
    #[inline]
    fn push_from_other(
        &mut self,
        dst_arena: &mut StringArena,
        other: &Self,
        src_slot: usize,
        src_arena: &StringArena,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<()> {
        match (self, other) {
            (Self::Int64(dst), Self::Int64(src)) => dst.push(src[src_slot]),
            (Self::UInt64(dst), Self::UInt64(src)) => dst.push(src[src_slot]),
            (Self::Bool(dst), Self::Bool(src)) => dst.push(src[src_slot]),
            (Self::Bytes(dst), Self::Bytes(src)) => match src[src_slot] {
                None => dst.push(None),
                Some(k) => {
                    let mut buf = [0u8; INLINE_STR_MAX];
                    let bytes = k.as_bytes(src_arena, &mut buf);
                    dst.push(Some(HashedStringKey::from_bytes(bytes, dst_arena, hasher)));
                }
            },
            _ => {
                return Err(DataFusionError::Internal(
                    "composite key merge column type mismatch".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Pushes `val` into this column (interning `> 12B` byte slices into `arena`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on column/value type mismatch.
    #[inline]
    fn push(
        &mut self,
        val: BorrowedKeyVal<'_>,
        arena: &mut StringArena,
        hasher: &LocalByteHasher,
    ) -> DataFusionResult<()> {
        match (self, val) {
            (Self::Int64(v), BorrowedKeyVal::Null) => v.push(None),
            (Self::Int64(v), BorrowedKeyVal::Int64(x)) => v.push(Some(x)),
            (Self::UInt64(v), BorrowedKeyVal::Null) => v.push(None),
            (Self::UInt64(v), BorrowedKeyVal::UInt64(x)) => v.push(Some(x)),
            (Self::Bool(v), BorrowedKeyVal::Null) => v.push(None),
            (Self::Bool(v), BorrowedKeyVal::Bool(x)) => v.push(Some(x)),
            (Self::Bytes(v), BorrowedKeyVal::Null) => v.push(None),
            (Self::Bytes(v), BorrowedKeyVal::Bytes(b)) => {
                v.push(Some(HashedStringKey::from_bytes(b, arena, hasher)));
            }
            _ => {
                return Err(DataFusionError::Internal(
                    "composite key column/value type mismatch".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// Compact open-addressed composite group table using [`FlatTagTable`] +
/// columnar key vectors + [`StringArena`] (zero per-row `Vec`/`String`
/// allocations and chunked pre-admission on [`FusedReservation`]).
struct CompositeGroupTable {
    table: FlatTagTable<u32>,
    hashes: Vec<u64>,
    counts: Vec<u64>,
    cols: Vec<CompactKeyCol>,
    arena: StringArena,
    hasher: LocalByteHasher,
    reservation: FusedReservation,
}

impl CompositeGroupTable {
    /// Creates an empty [`CompositeGroupTable`] for `group_scan_cols`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any group column type is
    /// unsupported.
    fn try_new(
        group_scan_cols: &[(usize, DataType)],
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let mut cols = Vec::with_capacity(group_scan_cols.len());
        for (_, dt) in group_scan_cols {
            cols.push(CompactKeyCol::new(ScalarKeyFamily::from_data_type(dt)?));
        }
        Ok(Self {
            table: FlatTagTable::new(),
            hashes: Vec::new(),
            counts: Vec::new(),
            cols,
            arena: StringArena::default(),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            reservation: FusedReservation::new("FusedTwoPassTopK::pass2", pool),
        })
    }

    /// Returns the number of distinct composite groups stored in this table.
    #[inline]
    fn len(&self) -> usize {
        self.counts.len()
    }

    /// Returns live allocated heap bytes across hash table, columns, and arena.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        let col_bytes: usize = self.cols.iter().map(CompactKeyCol::allocated_bytes).sum();
        self.table
            .allocation_size()
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.counts.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(col_bytes)
            .saturating_add(self.arena.allocated_bytes())
    }

    /// Pre-admits projected growth (including coexisting old + new buffers
    /// during table/vector/arena reallocation) before inserting a new group.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses projected table/column/arena growth.
    fn reserve_for_insert(&mut self, extra_arena_bytes: usize) -> DataFusionResult<()> {
        let next_len = self.counts.len().saturating_add(1);
        let vec_growing = next_len > self.counts.capacity();
        let projected_cap = if vec_growing {
            self.counts.capacity().saturating_mul(2).max(16)
        } else {
            self.counts.capacity()
        };
        let per_row_col_bytes: usize = self.cols.iter().map(CompactKeyCol::elem_bytes).sum();
        let per_row_total = per_row_col_bytes.saturating_add(2 * size_of::<u64>());
        let cur_table = self.table.allocation_size();
        let next_table = estimate_flat_tag_table_bytes(next_len);
        let table_est = if next_table > cur_table {
            cur_table.saturating_add(next_table)
        } else {
            cur_table
        };
        let vecs_est = if vec_growing {
            self.counts
                .capacity()
                .saturating_add(projected_cap)
                .saturating_mul(per_row_total)
        } else {
            projected_cap.saturating_mul(per_row_total)
        };
        let cur_arena = self.arena.allocated_bytes();
        let arena_projected = if extra_arena_bytes == 0 {
            cur_arena
        } else {
            cur_arena.saturating_add(
                cur_arena
                    .saturating_add(extra_arena_bytes)
                    .next_power_of_two(),
            )
        };
        let projected = table_est
            .saturating_add(vecs_est)
            .saturating_add(arena_projected);
        self.reservation.sync(projected)
    }

    /// Computes a combined 64-bit hash over borrowed composite key columns.
    #[inline]
    fn hash_probe(&self, vals: &[BorrowedKeyVal<'_>]) -> u64 {
        let mut h = 0x9e37_79b9_7f4a_7c15_u64;
        for &val in vals {
            let part = match val {
                BorrowedKeyVal::Null => NULL_KEY_HASH,
                BorrowedKeyVal::Bool(b) => mix_u64(u64::from(b) + 1),
                BorrowedKeyVal::Int64(v) => mix_u64(v.cast_unsigned()),
                BorrowedKeyVal::UInt64(v) => mix_u64(v),
                BorrowedKeyVal::Bytes(b) => HashedStringKey::hash_bytes(b, &self.hasher),
            };
            h = mix_u64(h.rotate_left(13) ^ part);
        }
        h
    }

    /// Probes or inserts borrowed composite key `vals`, adding `delta` to its
    /// group count.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the memory pool.
    fn add_group(&mut self, vals: &[BorrowedKeyVal<'_>], delta: u64) -> DataFusionResult<()> {
        let hash = self.hash_probe(vals);
        self.add_group_with_hash(vals, hash, delta)
    }

    /// Probes or inserts borrowed composite key `vals` with precomputed `hash`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the memory pool.
    fn add_group_with_hash(
        &mut self,
        vals: &[BorrowedKeyVal<'_>],
        hash: u64,
        delta: u64,
    ) -> DataFusionResult<()> {
        if let Some(&slot) = self.table.find(hash, |&s| {
            let idx = s as usize;
            if self.hashes[idx] != hash {
                return false;
            }
            for (col, &val) in self.cols.iter().zip(vals) {
                if !col.eq_val(idx, val, &self.arena) {
                    return false;
                }
            }
            true
        }) {
            let idx = slot as usize;
            self.counts[idx] = self.counts[idx].saturating_add(delta);
            return Ok(());
        }

        let mut extra_arena = 0usize;
        for &val in vals {
            if let BorrowedKeyVal::Bytes(b) = val
                && b.len() > INLINE_STR_MAX
            {
                extra_arena = extra_arena.saturating_add(b.len());
            }
        }
        self.reserve_for_insert(extra_arena)?;

        let slot = u32::try_from(self.counts.len()).expect("composite groups fit in u32");
        for (col, &val) in self.cols.iter_mut().zip(vals) {
            col.push(val, &mut self.arena, &self.hasher)?;
        }
        self.hashes.push(hash);
        self.counts.push(delta);
        let hashes_ref = &self.hashes;
        self.table
            .insert_unique(hash, slot, |&s| hashes_ref[s as usize]);
        Ok(())
    }

    /// Merges another worker's [`CompositeGroupTable`] into `self`, reusing
    /// cached 64-bit composite hashes with zero per-group or per-column heap
    /// probe allocations for any column width.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if merging exceeds the
    /// memory pool.
    fn merge_from(&mut self, other: Self) -> DataFusionResult<()> {
        for src_slot in 0..other.len() {
            let hash = other.hashes[src_slot];
            let cnt = other.counts[src_slot];
            if let Some(&slot) = self.table.find(hash, |&s| {
                let dst_slot = s as usize;
                if self.hashes[dst_slot] != hash {
                    return false;
                }
                for (dst_col, src_col) in self.cols.iter().zip(&other.cols) {
                    if !dst_col.eq_from_other(
                        dst_slot,
                        &self.arena,
                        src_col,
                        src_slot,
                        &other.arena,
                    ) {
                        return false;
                    }
                }
                true
            }) {
                let idx = slot as usize;
                self.counts[idx] = self.counts[idx].saturating_add(cnt);
                continue;
            }

            let extra_arena: usize = other
                .cols
                .iter()
                .map(|c| c.extra_arena_bytes_at(src_slot, &other.arena))
                .sum();
            self.reserve_for_insert(extra_arena)?;

            let slot = u32::try_from(self.counts.len()).expect("composite groups fit in u32");
            for (dst_col, src_col) in self.cols.iter_mut().zip(&other.cols) {
                dst_col.push_from_other(
                    &mut self.arena,
                    src_col,
                    src_slot,
                    &other.arena,
                    &self.hasher,
                )?;
            }
            self.hashes.push(hash);
            self.counts.push(cnt);
            let hashes_ref = &self.hashes;
            self.table
                .insert_unique(hash, slot, |&s| hashes_ref[s as usize]);
        }
        Ok(())
    }

    /// Estimates output Arrow batch bytes for `winning_slots`.
    fn estimate_emit_bytes(&self, winning_slots: &[usize]) -> usize {
        let mut total = winning_slots.len().saturating_mul(size_of::<i64>());
        for col in &self.cols {
            match col {
                CompactKeyCol::Int64(_) | CompactKeyCol::UInt64(_) => {
                    total = total.saturating_add(winning_slots.len().saturating_mul(16));
                }
                CompactKeyCol::Bool(_) => {
                    total = total.saturating_add(winning_slots.len().saturating_mul(2));
                }
                CompactKeyCol::Bytes(v) => {
                    for &s in winning_slots {
                        if let Some(k) = v[s] {
                            let mut buf = [0u8; INLINE_STR_MAX];
                            let b = k.as_bytes(&self.arena, &mut buf);
                            total = total.saturating_add(b.len().saturating_add(16));
                        }
                    }
                }
            }
        }
        total
    }

    /// Consumes this table and returns its governed [`FusedReservation`] after
    /// dropping all internal buffers.
    fn into_reservation(self) -> FusedReservation {
        let Self {
            table,
            hashes,
            counts,
            cols,
            arena,
            hasher: _,
            reservation,
        } = self;
        drop(table);
        drop(hashes);
        drop(counts);
        drop(cols);
        drop(arena);
        reservation
    }
}

/// Produces a zero-allocation [`BorrowedSortVal`] for `col` at group `slot`
/// without borrowing the full [`CompositeGroupTable`].
#[inline]
fn borrowed_col_sort_val<'a>(
    col: &'a CompactKeyCol,
    arena: &'a StringArena,
    slot: usize,
    inline_buf: &'a mut [u8; INLINE_STR_MAX],
) -> BorrowedSortVal<'a> {
    match col {
        CompactKeyCol::Int64(v) => BorrowedSortVal::I64(v[slot]),
        CompactKeyCol::UInt64(v) => BorrowedSortVal::U64(v[slot]),
        CompactKeyCol::Bool(v) => BorrowedSortVal::I64(v[slot].map(i64::from)),
        CompactKeyCol::Bytes(v) => {
            BorrowedSortVal::Slice(v[slot].map(|k| k.as_bytes(arena, inline_buf)))
        }
    }
}

/// Shared immutable configuration for Pass-2 parallel workers.
struct Pass2WorkerConfig {
    spec: Arc<FusedTwoPassTopKSpec>,
    object_store: Arc<dyn ObjectStore>,
    cancel: Option<CancellationToken>,
    pool: Arc<dyn MemoryPool>,
    admission: Arc<CompactAdmitSet>,
    diag: Option<TwoPassDiagCounters>,
}

/// Runs Pass 2 in parallel across [`MorselScheduler`] + `JoinSet` workers,
/// probing `admission` on the raw scalar column BEFORE decoding composite
/// columns and applying survivor-only Vortex `take` selection on mixed spans.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, or memory
/// exhaustion after aborting and draining all sibling workers.
async fn run_pass2_parallel(
    spec: Arc<FusedTwoPassTopKSpec>,
    object_store: Arc<dyn ObjectStore>,
    cancel: Option<CancellationToken>,
    pool: &Arc<dyn MemoryPool>,
    admission: Arc<CompactAdmitSet>,
    target_partitions: usize,
    diag: Option<&TwoPassDiagCounters>,
) -> DataFusionResult<CompositeGroupTable> {
    let shared = Arc::new(Pass2WorkerConfig {
        spec: Arc::clone(&spec),
        object_store,
        cancel,
        pool: Arc::clone(pool),
        admission,
        diag: diag.cloned(),
    });

    let merged = run_parallel_morsel_workers(
        &spec.file_scan_config,
        target_partitions,
        |worker_idx, seed, scheduler| {
            let cfg = Arc::clone(&shared);
            async move { run_pass2_worker(worker_idx, seed, scheduler, cfg).await }
        },
        CompositeGroupTable::merge_from,
    )
    .await?;

    match merged {
        Some(tbl) => Ok(tbl),
        None => CompositeGroupTable::try_new(&spec.group_scan_cols, pool),
    }
}

/// Per-worker mutable context passed through Pass-2 scan and scalar probing.
struct Pass2BatchCtx<'a> {
    spec: &'a FusedTwoPassTopKSpec,
    admission: &'a CompactAdmitSet,
    table: &'a mut CompositeGroupTable,
    /// Dedicated reservation for worker-local auxiliary buffers (`scratch`,
    /// `admitted_rows`, and row probe vectors) kept independent of
    /// `table.reservation` so table reconciliation never drops live aux charges.
    aux_reservation: &'a mut FusedReservation,
    scratch: &'a mut ScalarTileScratch,
    admitted_rows: &'a mut Vec<u32>,
    ctx: &'a mut ExecutionCtx,
    cancel: Option<&'a CancellationToken>,
    diag: Option<&'a TwoPassDiagCounters>,
}

/// Executes one Pass-2 worker starting from `seed` and draining remaining
/// morsels from `scheduler`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, or memory
/// exhaustion.
async fn run_pass2_worker(
    worker_idx: usize,
    seed: Morsel,
    scheduler: Arc<MorselScheduler>,
    cfg: Arc<Pass2WorkerConfig>,
) -> DataFusionResult<CompositeGroupTable> {
    let _overlap_guard = cfg.diag.as_ref().map(TwoPassDiagCounters::enter_worker);
    let mut table = CompositeGroupTable::try_new(&cfg.spec.group_scan_cols, &cfg.pool)?;
    let mut aux_reservation = FusedReservation::new("FusedTwoPassTopK::pass2_aux", &cfg.pool);
    let mut scratch = ScalarTileScratch::default();
    let mut admitted_rows: Vec<u32> = Vec::new();
    let vx_session = cfg.spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let mut next_morsel = Some(seed);
    while let Some(morsel) = next_morsel {
        if cfg
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        let open_fut = cfg.spec.vortex_source.open_scan_batches(
            Arc::clone(&cfg.object_store),
            &cfg.spec.file_scan_config,
            morsel.group_idx,
            morsel.file,
        )?;
        let mut batch_stream = match &cfg.cancel {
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
            let next_item = match &cfg.cancel {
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
            let mut batch_ctx = Pass2BatchCtx {
                spec: &cfg.spec,
                admission: &cfg.admission,
                table: &mut table,
                aux_reservation: &mut aux_reservation,
                scratch: &mut scratch,
                admitted_rows: &mut admitted_rows,
                ctx: &mut ctx,
                cancel: cfg.cancel.as_ref(),
                diag: cfg.diag.as_ref(),
            };
            consume_pass2_scan_batch(scan_batch, &mut batch_ctx)?;
        }
        next_morsel = scheduler.next_for_worker(worker_idx);
    }

    drop(admitted_rows);
    drop(scratch);
    drop(aux_reservation);
    Ok(table)
}

/// Pre-admits Pass-2 worker auxiliary buffers (`tile_scratch`, `admitted_rows`,
/// and row probe vector) against `aux_reservation` before allocating.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool refuses
/// the projected auxiliary buffer bytes.
fn pre_admit_pass2_aux(
    bctx: &mut Pass2BatchCtx<'_>,
    span_len: usize,
    include_tile_scratch: bool,
) -> DataFusionResult<()> {
    let tile_scratch_bytes = if include_tile_scratch
        && matches!(
            bctx.admission,
            CompactAdmitSet::I64(_) | CompactAdmitSet::U64(_)
        ) {
        size_of::<PrimitiveTileScratch<i64>>()
    } else {
        0
    };
    let next_admitted_cap = bctx.admitted_rows.capacity().max(span_len);
    let admitted_bytes = if next_admitted_cap > bctx.admitted_rows.capacity() {
        bctx.admitted_rows
            .capacity()
            .saturating_add(next_admitted_cap)
            .saturating_mul(size_of::<u32>())
    } else {
        next_admitted_cap.saturating_mul(size_of::<u32>())
    };
    let probe_bytes = bctx
        .spec
        .group_scan_cols
        .len()
        .saturating_mul(size_of::<BorrowedKeyVal<'_>>());
    bctx.aux_reservation.sync(
        tile_scratch_bytes
            .saturating_add(admitted_bytes)
            .saturating_add(probe_bytes),
    )?;
    if next_admitted_cap > bctx.admitted_rows.capacity() {
        bctx.admitted_rows
            .reserve_exact(next_admitted_cap - bctx.admitted_rows.len());
    }
    Ok(())
}

/// Consumes one [`VortexScanBatch`] in Pass 2, probing `admission` on the raw
/// scalar column BEFORE decoding composite columns and using Vortex `take` on
/// mixed spans so rejected rows are NEVER decoded into Arrow composite strings.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn consume_pass2_scan_batch(
    batch: VortexScanBatch,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<()> {
    let (scalar_scan_col, _) = bctx.spec.group_scan_cols[bctx.spec.scalar_group_pos];
    match batch {
        VortexScanBatch::Arrow(rb) => {
            if rb.num_rows() == 0 {
                return Ok(());
            }
            let num_rows = rb.num_rows();
            bctx.admitted_rows.clear();
            pre_admit_pass2_aux(bctx, num_rows, false)?;
            collect_admitted_rows_arrow(
                rb.column(scalar_scan_col).as_ref(),
                None,
                bctx.admission,
                bctx.admitted_rows,
            )?;
            if let Some(d) = bctx.diag {
                // Direct Arrow batches already carry decoded composite columns,
                // so count all rows as decoded and zero as rejected before decode.
                d.pass2_decoded_composite_rows.add(num_rows);
            }
            if bctx.admitted_rows.is_empty() {
                return Ok(());
            }
            let group_arrays: Vec<&dyn Array> = bctx
                .spec
                .group_scan_cols
                .iter()
                .map(|&(scan_col, _)| rb.column(scan_col).as_ref())
                .collect();
            aggregate_admitted_arrow_rows(&group_arrays, None, bctx.admitted_rows, bctx.table)
        }
        VortexScanBatch::Vortex(chunk) => {
            if chunk.is_empty() {
                return Ok(());
            }
            let mut outer_spans = Vec::new();
            peel_chunked_and_slice(&chunk, 0, chunk.len(), 0, &mut outer_spans);
            for (leaf, base_off, base_len, _) in outer_spans {
                if base_len == 0 {
                    continue;
                }
                check_cancelled(bctx.cancel)?;
                let struct_arr = leaf
                    .execute::<StructArray>(bctx.ctx)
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

                // 1. Probe ONLY the scalar column first (prepared primitive
                //    tiles when available, or single-column Arrow decode).
                // Pre-admit auxiliary buffers on the dedicated `aux_reservation`.
                bctx.admitted_rows.clear();
                pre_admit_pass2_aux(bctx, base_len, true)?;
                let scalar_arrow = probe_vortex_scalar_column(
                    struct_arr.unmasked_field(scalar_scan_col),
                    base_off,
                    base_len,
                    &base_ancestor,
                    bctx,
                )?;

                let surviving = bctx.admitted_rows.len();
                let rejected = base_len.saturating_sub(surviving);
                if let Some(d) = bctx.diag
                    && rejected > 0
                {
                    d.pass2_rejected_before_decode.add(rejected);
                }

                // Short-circuit: zero admitted rows in this span -> NEVER decode
                // any composite string/binary column!
                if surviving == 0 {
                    continue;
                }

                if let Some(d) = bctx.diag {
                    d.pass2_decoded_composite_rows.add(surviving);
                }

                let ancestor_mask = match &base_ancestor {
                    Validity::NonNullable | Validity::AllValid => None,
                    _ => Some(
                        base_ancestor
                            .execute_mask(base_len, bctx.ctx)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?,
                    ),
                };

                // 2. Decode ONLY surviving rows of composite columns via Vortex
                //    `take` when `surviving < base_len` so rejected rows never
                //    undergo string decoding!
                let use_take = surviving < base_len;
                let take_indices: Option<VortexArrayRef> = use_take.then(|| {
                    PrimitiveArray::from_iter(bctx.admitted_rows.iter().copied()).into_array()
                });

                let mut owned_arrays: Vec<ArrayRef> =
                    Vec::with_capacity(bctx.spec.group_scan_cols.len());
                let mut reused_full_scalar = false;
                for (pos, &(scan_col, _)) in bctx.spec.group_scan_cols.iter().enumerate() {
                    if pos == bctx.spec.scalar_group_pos
                        && let Some(arr) = scalar_arrow.as_ref()
                    {
                        owned_arrays.push(Arc::clone(arr));
                        reused_full_scalar = use_take;
                        continue;
                    }
                    let field_arr = struct_arr.unmasked_field(scan_col);
                    let sliced = if base_off == 0 && base_len == field_arr.len() {
                        field_arr.clone()
                    } else {
                        field_arr
                            .slice(base_off..base_off + base_len)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?
                    };
                    let target = if let Some(ref idx_arr) = take_indices {
                        sliced
                            .take(idx_arr.clone())
                            .map_err(|e| DataFusionError::External(Box::new(e)))?
                    } else {
                        sliced
                    };
                    let arrow_col = target
                        .execute_arrow(None, bctx.ctx)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    owned_arrays.push(arrow_col);
                }

                let array_refs: Vec<&dyn Array> = owned_arrays.iter().map(Arc::as_ref).collect();
                if use_take {
                    aggregate_taken_arrow_rows(
                        &array_refs,
                        bctx.spec.scalar_group_pos,
                        reused_full_scalar,
                        ancestor_mask.as_ref(),
                        bctx.admitted_rows,
                        bctx.table,
                    )?;
                } else {
                    aggregate_admitted_arrow_rows(
                        &array_refs,
                        ancestor_mask.as_ref(),
                        bctx.admitted_rows,
                        bctx.table,
                    )?;
                }
            }
            Ok(())
        }
    }
}

/// Context passed into prepared primitive tile probing in Pass 2.
struct PreparedProbeCtx<'a, T: FastLanesChunkUnpack> {
    local_start: usize,
    admit_null: bool,
    scratch: &'a mut PrimitiveTileScratch<T>,
    admitted_rows: &'a mut Vec<u32>,
    ctx: &'a mut ExecutionCtx,
    cancel: Option<&'a CancellationToken>,
}

/// Probes ONLY the Vortex scalar column against `bctx.admission`, populating
/// `bctx.admitted_rows` (relative to `0..base_len`). Returns `Some(arrow_arr)`
/// when the scalar column was already decoded to Arrow so Pass 2 can reuse it
/// without decoding twice.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation or Vortex/Arrow decode failure.
fn probe_vortex_scalar_column(
    field_arr: &VortexArrayRef,
    base_off: usize,
    base_len: usize,
    ancestor: &Validity,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<Option<ArrayRef>> {
    let mut col_spans = Vec::new();
    peel_chunked_and_slice(field_arr, base_off, base_len, 0, &mut col_spans);
    let admit_null = bctx.admission.admit_null();

    // Fast prepared-tile primitive path when every peeled span is a supported primitive.
    if matches!(
        bctx.admission,
        CompactAdmitSet::I64(_) | CompactAdmitSet::U64(_)
    ) {
        let mut all_prepared = true;
        for &(ref col_leaf, span_off, span_len, local_start) in &col_spans {
            if span_len == 0 {
                continue;
            }
            check_cancelled(bctx.cancel)?;
            let span_ancestor = if local_start == 0 && span_len == base_len {
                ancestor.clone()
            } else {
                slice_validity(ancestor, local_start, span_len)?
            };
            let unwrapped = unwrap_prim_extension(unwrap_shared(col_leaf.clone()));
            let sliced = if span_off == 0 && span_len == unwrapped.len() {
                unwrapped
            } else {
                unwrapped
                    .slice(span_off..span_off + span_len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let ok = if let DType::Primitive(ptype, _) = sliced.dtype() {
                match (ptype, bctx.admission) {
                    (PType::I8, CompactAdmitSet::I64(set)) => {
                        let buf = bctx.scratch.i8.get_or_insert_with(Box::default);
                        try_probe_prepared_signed::<i8>(
                            &sliced,
                            &span_ancestor,
                            set,
                            PreparedProbeCtx {
                                local_start,
                                admit_null,
                                scratch: buf,
                                admitted_rows: bctx.admitted_rows,
                                ctx: bctx.ctx,
                                cancel: bctx.cancel,
                            },
                        )?
                    }
                    (PType::I16, CompactAdmitSet::I64(set)) => {
                        let buf = bctx.scratch.i16.get_or_insert_with(Box::default);
                        try_probe_prepared_signed::<i16>(
                            &sliced,
                            &span_ancestor,
                            set,
                            PreparedProbeCtx {
                                local_start,
                                admit_null,
                                scratch: buf,
                                admitted_rows: bctx.admitted_rows,
                                ctx: bctx.ctx,
                                cancel: bctx.cancel,
                            },
                        )?
                    }
                    (PType::I32, CompactAdmitSet::I64(set)) => {
                        let buf = bctx.scratch.i32.get_or_insert_with(Box::default);
                        try_probe_prepared_signed::<i32>(
                            &sliced,
                            &span_ancestor,
                            set,
                            PreparedProbeCtx {
                                local_start,
                                admit_null,
                                scratch: buf,
                                admitted_rows: bctx.admitted_rows,
                                ctx: bctx.ctx,
                                cancel: bctx.cancel,
                            },
                        )?
                    }
                    (PType::I64, CompactAdmitSet::I64(set)) => {
                        let buf = bctx.scratch.i64.get_or_insert_with(Box::default);
                        try_probe_prepared_signed::<i64>(
                            &sliced,
                            &span_ancestor,
                            set,
                            PreparedProbeCtx {
                                local_start,
                                admit_null,
                                scratch: buf,
                                admitted_rows: bctx.admitted_rows,
                                ctx: bctx.ctx,
                                cancel: bctx.cancel,
                            },
                        )?
                    }
                    (PType::U8, CompactAdmitSet::U64(set)) => {
                        let buf = bctx.scratch.u8.get_or_insert_with(Box::default);
                        try_probe_prepared_unsigned::<u8>(
                            &sliced,
                            &span_ancestor,
                            set,
                            PreparedProbeCtx {
                                local_start,
                                admit_null,
                                scratch: buf,
                                admitted_rows: bctx.admitted_rows,
                                ctx: bctx.ctx,
                                cancel: bctx.cancel,
                            },
                        )?
                    }
                    (PType::U16, CompactAdmitSet::U64(set)) => {
                        let buf = bctx.scratch.u16.get_or_insert_with(Box::default);
                        try_probe_prepared_unsigned::<u16>(
                            &sliced,
                            &span_ancestor,
                            set,
                            PreparedProbeCtx {
                                local_start,
                                admit_null,
                                scratch: buf,
                                admitted_rows: bctx.admitted_rows,
                                ctx: bctx.ctx,
                                cancel: bctx.cancel,
                            },
                        )?
                    }
                    (PType::U32, CompactAdmitSet::U64(set)) => {
                        let buf = bctx.scratch.u32.get_or_insert_with(Box::default);
                        try_probe_prepared_unsigned::<u32>(
                            &sliced,
                            &span_ancestor,
                            set,
                            PreparedProbeCtx {
                                local_start,
                                admit_null,
                                scratch: buf,
                                admitted_rows: bctx.admitted_rows,
                                ctx: bctx.ctx,
                                cancel: bctx.cancel,
                            },
                        )?
                    }
                    (PType::U64, CompactAdmitSet::U64(set)) => {
                        let buf = bctx.scratch.u64.get_or_insert_with(Box::default);
                        try_probe_prepared_unsigned::<u64>(
                            &sliced,
                            &span_ancestor,
                            set,
                            PreparedProbeCtx {
                                local_start,
                                admit_null,
                                scratch: buf,
                                admitted_rows: bctx.admitted_rows,
                                ctx: bctx.ctx,
                                cancel: bctx.cancel,
                            },
                        )?
                    }
                    _ => false,
                }
            } else {
                false
            };
            if !ok {
                all_prepared = false;
                break;
            }
        }
        if all_prepared {
            return Ok(None);
        }
        bctx.admitted_rows.clear();
    }

    // Single-column Arrow fallback (strings, booleans, or non-prepared primitives).
    let sliced = if base_off == 0 && base_len == field_arr.len() {
        field_arr.clone()
    } else {
        field_arr
            .slice(base_off..base_off + base_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let arrow_arr = sliced
        .execute_arrow(None, bctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let ancestor_mask = match ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(base_len, bctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    collect_admitted_rows_arrow(
        arrow_arr.as_ref(),
        ancestor_mask.as_ref(),
        bctx.admission,
        bctx.admitted_rows,
    )?;
    Ok(Some(arrow_arr))
}

/// Probes a prepared signed integer span against `set`, appending admitted row
/// indices (`pctx.local_start + idx`) into `pctx.admitted_rows`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation or tile decode failure.
fn try_probe_prepared_signed<T: FastLanesChunkUnpack + SignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    set: &FlatU64AdmitSet,
    pctx: PreparedProbeCtx<'_, T>,
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, pctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0usize;
    while row < len {
        check_cancelled(pctx.cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, pctx.scratch)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        match tile.validity {
            TileValidity::AllNull => {
                if pctx.admit_null {
                    for i in 0..tile.values.len() {
                        pctx.admitted_rows.push(
                            u32::try_from(pctx.local_start + row + i)
                                .expect("row index fits in u32"),
                        );
                    }
                }
            }
            TileValidity::AllValid => {
                for (i, &raw) in tile.values.iter().enumerate() {
                    if set.is_admitted(raw.into_i64().cast_unsigned()) {
                        pctx.admitted_rows.push(
                            u32::try_from(pctx.local_start + row + i)
                                .expect("row index fits in u32"),
                        );
                    }
                }
            }
            TileValidity::Mask(mask) => {
                for (i, (&raw, &is_valid)) in tile.values.iter().zip(mask.iter()).enumerate() {
                    let admitted = if is_valid {
                        set.is_admitted(raw.into_i64().cast_unsigned())
                    } else {
                        pctx.admit_null
                    };
                    if admitted {
                        pctx.admitted_rows.push(
                            u32::try_from(pctx.local_start + row + i)
                                .expect("row index fits in u32"),
                        );
                    }
                }
            }
        }
        row = end;
    }
    Ok(true)
}

/// Probes a prepared unsigned integer span against `set`, appending admitted
/// row indices (`pctx.local_start + idx`) into `pctx.admitted_rows`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation or tile decode failure.
fn try_probe_prepared_unsigned<T: FastLanesChunkUnpack + UnsignedTileInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    set: &FlatU64AdmitSet,
    pctx: PreparedProbeCtx<'_, T>,
) -> DataFusionResult<bool> {
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, pctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        return Ok(false);
    };
    let len = prepared.len();
    let mut row = 0usize;
    while row < len {
        check_cancelled(pctx.cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let tile = prepared
            .decode_tile(row..end, pctx.scratch)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        match tile.validity {
            TileValidity::AllNull => {
                if pctx.admit_null {
                    for i in 0..tile.values.len() {
                        pctx.admitted_rows.push(
                            u32::try_from(pctx.local_start + row + i)
                                .expect("row index fits in u32"),
                        );
                    }
                }
            }
            TileValidity::AllValid => {
                for (i, &raw) in tile.values.iter().enumerate() {
                    if set.is_admitted(raw.into_u64()) {
                        pctx.admitted_rows.push(
                            u32::try_from(pctx.local_start + row + i)
                                .expect("row index fits in u32"),
                        );
                    }
                }
            }
            TileValidity::Mask(mask) => {
                for (i, (&raw, &is_valid)) in tile.values.iter().zip(mask.iter()).enumerate() {
                    let admitted = if is_valid {
                        set.is_admitted(raw.into_u64())
                    } else {
                        pctx.admit_null
                    };
                    if admitted {
                        pctx.admitted_rows.push(
                            u32::try_from(pctx.local_start + row + i)
                                .expect("row index fits in u32"),
                        );
                    }
                }
            }
        }
        row = end;
    }
    Ok(true)
}

/// Probes an Arrow scalar array against `admission` using zero-allocation
/// borrowed values, appending admitted row indices into `admitted_rows`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on unsupported Arrow data types.
fn collect_admitted_rows_arrow(
    array: &dyn Array,
    ancestor_mask: Option<&vortex::mask::Mask>,
    admission: &CompactAdmitSet,
    admitted_rows: &mut Vec<u32>,
) -> DataFusionResult<()> {
    let admit_null = admission.admit_null();
    for row in 0..array.len() {
        let is_admitted = if ancestor_is_valid(ancestor_mask, row) {
            match extract_borrowed_val(array, row)? {
                BorrowedKeyVal::Null => admit_null,
                BorrowedKeyVal::Int64(v) => admission.is_admitted_i64(v),
                BorrowedKeyVal::UInt64(v) => admission.is_admitted_u64(v),
                BorrowedKeyVal::Bool(v) => admission.is_admitted_bool(v),
                BorrowedKeyVal::Bytes(b) => admission.is_admitted_bytes(b),
            }
        } else {
            admit_null
        };
        if is_admitted {
            admitted_rows.push(u32::try_from(row).expect("batch row fits in u32"));
        }
    }
    Ok(())
}

/// Aggregates survivor-only `take`-compacted Arrow columns into `table`.
///
/// When `reused_full_scalar` is `true`, `group_arrays[scalar_group_pos]` has
/// full span length (indexed at `admitted_rows[i]`), while all other columns
/// are `take`-compacted to `0..admitted_rows.len()` (indexed at `i`).
///
/// # Errors
///
/// Returns a [`DataFusionError`] on decode or memory exhaustion.
fn aggregate_taken_arrow_rows(
    group_arrays: &[&dyn Array],
    scalar_group_pos: usize,
    reused_full_scalar: bool,
    ancestor_mask: Option<&vortex::mask::Mask>,
    admitted_rows: &[u32],
    table: &mut CompositeGroupTable,
) -> DataFusionResult<()> {
    let mut probe_buf = Vec::with_capacity(group_arrays.len());
    for (compact_idx, &orig_row_u32) in admitted_rows.iter().enumerate() {
        let orig_row = orig_row_u32 as usize;
        probe_buf.clear();
        let valid = ancestor_is_valid(ancestor_mask, orig_row);
        for (pos, &arr) in group_arrays.iter().enumerate() {
            if valid {
                let row = if reused_full_scalar && pos == scalar_group_pos {
                    orig_row
                } else {
                    compact_idx
                };
                probe_buf.push(extract_borrowed_val(arr, row)?);
            } else {
                probe_buf.push(BorrowedKeyVal::Null);
            }
        }
        table.add_group(&probe_buf, 1)?;
    }
    Ok(())
}

/// Aggregates ONLY `admitted_rows` from full-span `group_arrays` into `table`
/// with zero per-row `Vec`/`String` allocation.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on decode or memory exhaustion.
fn aggregate_admitted_arrow_rows(
    group_arrays: &[&dyn Array],
    ancestor_mask: Option<&vortex::mask::Mask>,
    admitted_rows: &[u32],
    table: &mut CompositeGroupTable,
) -> DataFusionResult<()> {
    let mut probe_buf = Vec::with_capacity(group_arrays.len());
    for &row_u32 in admitted_rows {
        let row = row_u32 as usize;
        probe_buf.clear();
        let valid = ancestor_is_valid(ancestor_mask, row);
        for &arr in group_arrays {
            if valid {
                probe_buf.push(extract_borrowed_val(arr, row)?);
            } else {
                probe_buf.push(BorrowedKeyVal::Null);
            }
        }
        table.add_group(&probe_buf, 1)?;
    }
    Ok(())
}

// ============================================================================
// Shared Vortex / Arrow helpers
// ============================================================================

/// Checks `cancel` and returns a cancellation execution error if triggered.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] when `cancel` is cancelled.
#[inline]
fn check_cancelled(cancel: Option<&CancellationToken>) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    Ok(())
}

/// Returns `true` when `row` is valid in `ancestor_mask` (or when `None`).
#[inline]
fn ancestor_is_valid(ancestor_mask: Option<&vortex::mask::Mask>, row: usize) -> bool {
    ancestor_mask.is_none_or(|m| m.value(row))
}

/// Unwraps any outer `vortex.shared` wrappers on `array`.
fn unwrap_shared(mut array: VortexArrayRef) -> VortexArrayRef {
    while let Some(shared) = array.as_opt::<Shared>() {
        array = shared.current_array_ref().clone();
    }
    array
}

/// Unwraps primitive-backed `vortex.ext` wrappers (`Date32`/`Date64`/`Timestamp`).
fn unwrap_prim_extension(mut array: VortexArrayRef) -> VortexArrayRef {
    while let Some(ext) = array.as_opt::<Extension>() {
        let storage = ext.storage_array().clone();
        if storage.dtype().is_primitive() {
            array = storage;
        } else {
            break;
        }
    }
    array
}

/// Recursively peels `vortex.chunked` and `vortex.slice` wrappers over window
/// `offset..offset + len` into `(leaf_array, leaf_offset, span_len, local_start)`.
fn peel_chunked_and_slice(
    arr: &VortexArrayRef,
    offset: usize,
    len: usize,
    local_start: usize,
    out: &mut Vec<(VortexArrayRef, usize, usize, usize)>,
) {
    if len == 0 {
        return;
    }
    if let Some(shared) = arr.as_opt::<Shared>() {
        peel_chunked_and_slice(shared.current_array_ref(), offset, len, local_start, out);
        return;
    }
    if let Some(sliced) = arr.as_opt::<Slice>() {
        let range = sliced.slice_range();
        peel_chunked_and_slice(sliced.child(), range.start + offset, len, local_start, out);
        return;
    }
    if let Some(chunked) = arr.as_opt::<Chunked>() {
        let mut remaining = len;
        let mut skip = offset;
        let mut cur_local = local_start;
        for chunk in chunked.iter_chunks() {
            let clen = chunk.len();
            if skip >= clen {
                skip -= clen;
                continue;
            }
            let take = remaining.min(clen - skip);
            peel_chunked_and_slice(chunk, skip, take, cur_local, out);
            skip = 0;
            remaining -= take;
            cur_local += take;
            if remaining == 0 {
                break;
            }
        }
        return;
    }
    out.push((arr.clone(), offset, len, local_start));
}

/// Slices a [`Validity`] to `start..start + len`.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if Vortex validity slicing fails.
fn slice_validity(validity: &Validity, start: usize, len: usize) -> DataFusionResult<Validity> {
    match validity {
        Validity::NonNullable => Ok(Validity::NonNullable),
        Validity::AllValid => Ok(Validity::AllValid),
        Validity::AllInvalid => Ok(Validity::AllInvalid),
        Validity::Array(_) => validity
            .slice(start..start + len)
            .map_err(|e| DataFusionError::External(Box::new(e))),
    }
}

/// Extracts a zero-allocation [`BorrowedKeyVal`] from `array` at `row`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on unsupported Arrow data types or
/// invalid dictionary indices.
fn extract_borrowed_val(array: &dyn Array, row: usize) -> DataFusionResult<BorrowedKeyVal<'_>> {
    if let DataType::Dictionary(key_type, _) = array.data_type() {
        return extract_dict_borrowed_val(array, key_type, row);
    }
    if array.is_null(row) {
        return Ok(BorrowedKeyVal::Null);
    }
    match array.data_type() {
        DataType::Utf8 => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<StringArray>(array)?.value(row).as_bytes(),
        )),
        DataType::LargeUtf8 => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<LargeStringArray>(array)?
                .value(row)
                .as_bytes(),
        )),
        DataType::Utf8View => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<StringViewArray>(array)?
                .value(row)
                .as_bytes(),
        )),
        DataType::Binary => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<BinaryArray>(array)?.value(row),
        )),
        DataType::LargeBinary => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<LargeBinaryArray>(array)?.value(row),
        )),
        DataType::BinaryView => Ok(BorrowedKeyVal::Bytes(
            downcast_arr::<BinaryViewArray>(array)?.value(row),
        )),
        DataType::Boolean => Ok(BorrowedKeyVal::Bool(
            downcast_arr::<BooleanArray>(array)?.value(row),
        )),
        DataType::Int8 => Ok(BorrowedKeyVal::Int64(i64::from(
            downcast_arr::<Int8Array>(array)?.value(row),
        ))),
        DataType::Int16 => Ok(BorrowedKeyVal::Int64(i64::from(
            downcast_arr::<Int16Array>(array)?.value(row),
        ))),
        DataType::Int32 => Ok(BorrowedKeyVal::Int64(i64::from(
            downcast_arr::<Int32Array>(array)?.value(row),
        ))),
        DataType::Int64 => Ok(BorrowedKeyVal::Int64(
            downcast_arr::<Int64Array>(array)?.value(row),
        )),
        DataType::Date32 => Ok(BorrowedKeyVal::Int64(i64::from(
            downcast_arr::<Date32Array>(array)?.value(row),
        ))),
        DataType::Date64 => Ok(BorrowedKeyVal::Int64(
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
            Ok(BorrowedKeyVal::Int64(v))
        }
        DataType::UInt8 => Ok(BorrowedKeyVal::UInt64(u64::from(
            downcast_arr::<UInt8Array>(array)?.value(row),
        ))),
        DataType::UInt16 => Ok(BorrowedKeyVal::UInt64(u64::from(
            downcast_arr::<UInt16Array>(array)?.value(row),
        ))),
        DataType::UInt32 => Ok(BorrowedKeyVal::UInt64(u64::from(
            downcast_arr::<UInt32Array>(array)?.value(row),
        ))),
        DataType::UInt64 => Ok(BorrowedKeyVal::UInt64(
            downcast_arr::<UInt64Array>(array)?.value(row),
        )),
        other => Err(DataFusionError::Execution(format!(
            "unsupported two-pass composite key type: {other:?}"
        ))),
    }
}

/// Resolves a dictionary-encoded array entry at `row` into a borrowed value.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on unsupported dictionary key types
/// or negative dictionary indices.
fn extract_dict_borrowed_val<'a>(
    array: &'a dyn Array,
    key_type: &DataType,
    row: usize,
) -> DataFusionResult<BorrowedKeyVal<'a>> {
    fn resolve<K: ArrowDictionaryKeyType>(
        array: &dyn Array,
        row: usize,
    ) -> DataFusionResult<BorrowedKeyVal<'_>>
    where
        K::Native: TryInto<usize>,
    {
        let dict = downcast_arr::<DictionaryArray<K>>(array)?;
        if dict.is_null(row) {
            return Ok(BorrowedKeyVal::Null);
        }
        let idx =
            dict.keys().value(row).try_into().map_err(|_| {
                DataFusionError::Execution("negative dictionary key index".to_owned())
            })?;
        extract_borrowed_val(dict.values().as_ref(), idx)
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

/// Emits the final sorted and sliced Top-K [`RecordBatch`] from `table` for
/// ONLY the `winning_slots`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if array encoding or batch construction fails.
fn emit_compact_two_pass_batch(
    spec: &FusedTwoPassTopKSpec,
    table: &CompositeGroupTable,
    winning_slots: &[usize],
    winning_acc: &[AccSlot],
) -> DataFusionResult<RecordBatch> {
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(spec.output_col_map.len());
    for (out_idx, mapping) in spec.output_col_map.iter().enumerate() {
        let out_dt = spec.output_schema.field(out_idx).data_type();
        let col: ArrayRef = match mapping {
            TwoPassOutputCol::CountStar => {
                let vals: Vec<i64> = winning_acc
                    .iter()
                    .map(|s| i64::try_from(s.lo).unwrap_or(i64::MAX))
                    .collect();
                Arc::new(Int64Array::from(vals))
            }
            TwoPassOutputCol::GroupCol(pos) => {
                emit_compact_key_column(out_dt, &table.cols[*pos], &table.arena, winning_slots)?
            }
        };
        columns.push(col);
    }
    RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Encodes one [`CompactKeyCol`] for `winning_slots` into an Arrow array of
/// `dt`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on invalid UTF-8 bytes, integer overflow, or
/// unsupported output types.
fn emit_compact_key_column(
    dt: &DataType,
    col: &CompactKeyCol,
    arena: &StringArena,
    winning_slots: &[usize],
) -> DataFusionResult<ArrayRef> {
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    match (dt, col) {
        (DataType::Utf8, CompactKeyCol::Bytes(v)) => {
            let mut b = StringBuilder::new();
            for &s in winning_slots {
                match v[s] {
                    None => b.append_null(),
                    Some(k) => {
                        let bytes = k.as_bytes(arena, &mut inline_buf);
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        b.append_value(text);
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        (DataType::LargeUtf8, CompactKeyCol::Bytes(v)) => {
            let mut b = LargeStringBuilder::new();
            for &s in winning_slots {
                match v[s] {
                    None => b.append_null(),
                    Some(k) => {
                        let bytes = k.as_bytes(arena, &mut inline_buf);
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        b.append_value(text);
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        (DataType::Utf8View, CompactKeyCol::Bytes(v)) => {
            let mut b = StringViewBuilder::new();
            for &s in winning_slots {
                match v[s] {
                    None => b.append_null(),
                    Some(k) => {
                        let bytes = k.as_bytes(arena, &mut inline_buf);
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        b.append_value(text);
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        (DataType::Binary, CompactKeyCol::Bytes(v)) => {
            let mut b = BinaryBuilder::new();
            for &s in winning_slots {
                match v[s] {
                    None => b.append_null(),
                    Some(k) => b.append_value(k.as_bytes(arena, &mut inline_buf)),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        (DataType::LargeBinary, CompactKeyCol::Bytes(v)) => {
            let mut b = LargeBinaryBuilder::new();
            for &s in winning_slots {
                match v[s] {
                    None => b.append_null(),
                    Some(k) => b.append_value(k.as_bytes(arena, &mut inline_buf)),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        (DataType::BinaryView, CompactKeyCol::Bytes(v)) => {
            let mut b = BinaryViewBuilder::new();
            for &s in winning_slots {
                match v[s] {
                    None => b.append_null(),
                    Some(k) => b.append_value(k.as_bytes(arena, &mut inline_buf)),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        (DataType::Boolean, CompactKeyCol::Bool(v)) => {
            let mut b = BooleanBuilder::new();
            for &s in winning_slots {
                match v[s] {
                    None => b.append_null(),
                    Some(x) => b.append_value(x),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        (DataType::Int8, CompactKeyCol::Int64(v)) => {
            let vals: Vec<Option<i8>> = winning_slots
                .iter()
                .map(|&s| {
                    v[s].map(|x| {
                        i8::try_from(x)
                            .map_err(|_| DataFusionError::Internal("i8 overflow".to_owned()))
                    })
                    .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int8Array::from(vals)))
        }
        (DataType::Int16, CompactKeyCol::Int64(v)) => {
            let vals: Vec<Option<i16>> = winning_slots
                .iter()
                .map(|&s| {
                    v[s].map(|x| {
                        i16::try_from(x)
                            .map_err(|_| DataFusionError::Internal("i16 overflow".to_owned()))
                    })
                    .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int16Array::from(vals)))
        }
        (DataType::Int32, CompactKeyCol::Int64(v)) => {
            let vals: Vec<Option<i32>> = winning_slots
                .iter()
                .map(|&s| {
                    v[s].map(|x| {
                        i32::try_from(x)
                            .map_err(|_| DataFusionError::Internal("i32 overflow".to_owned()))
                    })
                    .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Int32Array::from(vals)))
        }
        (DataType::Int64, CompactKeyCol::Int64(v)) => {
            let vals: Vec<Option<i64>> = winning_slots.iter().map(|&s| v[s]).collect();
            Ok(Arc::new(Int64Array::from(vals)))
        }
        (DataType::Date32, CompactKeyCol::Int64(v)) => {
            let vals: Vec<Option<i32>> = winning_slots
                .iter()
                .map(|&s| {
                    v[s].map(|x| {
                        i32::try_from(x)
                            .map_err(|_| DataFusionError::Internal("Date32 overflow".to_owned()))
                    })
                    .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(Date32Array::from(vals)))
        }
        (DataType::Date64, CompactKeyCol::Int64(v)) => {
            let vals: Vec<Option<i64>> = winning_slots.iter().map(|&s| v[s]).collect();
            Ok(Arc::new(Date64Array::from(vals)))
        }
        (DataType::Timestamp(unit, tz), CompactKeyCol::Int64(v)) => {
            let vals: Vec<Option<i64>> = winning_slots.iter().map(|&s| v[s]).collect();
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
        (DataType::UInt8, CompactKeyCol::UInt64(v)) => {
            let vals: Vec<Option<u8>> = winning_slots
                .iter()
                .map(|&s| {
                    v[s].map(|x| {
                        u8::try_from(x)
                            .map_err(|_| DataFusionError::Internal("u8 overflow".to_owned()))
                    })
                    .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt8Array::from(vals)))
        }
        (DataType::UInt16, CompactKeyCol::UInt64(v)) => {
            let vals: Vec<Option<u16>> = winning_slots
                .iter()
                .map(|&s| {
                    v[s].map(|x| {
                        u16::try_from(x)
                            .map_err(|_| DataFusionError::Internal("u16 overflow".to_owned()))
                    })
                    .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt16Array::from(vals)))
        }
        (DataType::UInt32, CompactKeyCol::UInt64(v)) => {
            let vals: Vec<Option<u32>> = winning_slots
                .iter()
                .map(|&s| {
                    v[s].map(|x| {
                        u32::try_from(x)
                            .map_err(|_| DataFusionError::Internal("u32 overflow".to_owned()))
                    })
                    .transpose()
                })
                .collect::<DataFusionResult<_>>()?;
            Ok(Arc::new(UInt32Array::from(vals)))
        }
        (DataType::UInt64, CompactKeyCol::UInt64(v)) => {
            let vals: Vec<Option<u64>> = winning_slots.iter().map(|&s| v[s]).collect();
            Ok(Arc::new(UInt64Array::from(vals)))
        }
        (other, _) => Err(DataFusionError::Execution(format!(
            "unsupported emitted two-pass key type: {other:?}"
        ))),
    }
}

/// Extracts one [`CompositeKeyVal`] from `array` at `row`, unwrapping
/// dictionary encoding when present (shared with sibling fused operators).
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

/// Encodes group key column `pos` from `winners` into an Arrow array of `dt`
/// (shared with sibling fused operators).
///
/// # Errors
///
/// Returns a [`DataFusionError`] on mismatched value types or integer overflow.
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use arrow::array::{
        Date32Array, Int16Array, Int64Array, RecordBatch, StringArray, StringViewArray,
        TimestampMicrosecondArray,
    };
    use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
    use bytes::Bytes;
    use datafusion::catalog::Session;
    use datafusion::datasource::{TableProvider, TableType};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use datafusion::physical_plan::metrics::MetricValue;
    use datafusion::physical_plan::{ExecutionPlan, collect, displayable};
    use datafusion::prelude::{Expr, SessionConfig, SessionContext};
    use object_store::ObjectStoreExt as _;
    use object_store::path::Path as ObjectPath;
    use tokio::sync::Barrier;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::vala::api::QueryClass;

    use super::*;
    use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
    use crate::catalog::iceberg_storage::BifrostIcebergStorage;
    use crate::oracle::bindings::{OracleExecutionGrant, bind_test_session};
    use crate::oracle::exec::{HotFileSource, HotObjects, hot_file_scan};
    use crate::oracle::fused::fuse_vortex_plans;
    use crate::oracle::vortex_engine::planner::fuse_vortex_plans as fuse_vortex_engine_plans;
    use crate::oracle::vortex_scan::{bind_plan_attempt_context, vortex_source_with_options};
    use crate::resources::{OracleResources, OracleSessionShape};
    use crate::storage::{BifrostStorage, BifrostStorageConfig, BifrostStoragePolicy};
    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    struct ParityFixture {
        _dir: tempfile::TempDir,
        warehouse: Arc<BifrostIcebergStorage>,
    }

    impl ParityFixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let oracle = OracleResources::for_test();
            let managed_bytes = oracle
                .snapshot()
                .expect("snapshot")
                .plan
                .managed_memory_bytes as u64;
            let policy =
                BifrostStoragePolicy::resolve(BifrostStorageConfig::default(), managed_bytes, true)
                    .expect("policy");
            let storage = BifrostStorage::new(
                &wyrd_storage::BackendConfig::Local {
                    root: dir.path().to_path_buf(),
                },
                policy,
            )
            .expect("storage")
            .with_oracle_caches(&oracle.metadata())
            .expect("caches");
            let warehouse = Arc::new(BifrostIcebergStorage::new(
                Arc::new(storage),
                &format!("file://{}", dir.path().display()),
            ));
            Self {
                _dir: dir,
                warehouse,
            }
        }
    }

    #[derive(Debug)]
    struct MultiFileTable {
        schema: SchemaRef,
        warehouse: Arc<BifrostIcebergStorage>,
        tenant: DataTenantId,
        files: Vec<(String, usize)>,
        max_partitions: Option<usize>,
    }

    #[async_trait::async_trait]
    impl TableProvider for MultiFileTable {
        fn schema(&self) -> SchemaRef {
            Arc::clone(&self.schema)
        }

        fn table_type(&self) -> TableType {
            TableType::Base
        }

        async fn scan(
            &self,
            _state: &dyn Session,
            projection: Option<&[usize]>,
            _filters: &[Expr],
            _limit: Option<usize>,
        ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
            let source = vortex_source_with_options(
                &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
                self.tenant,
                &self.schema,
                true,
                None,
            );
            let hot_files = self
                .files
                .iter()
                .map(|(location, size_bytes)| HotFileSource {
                    location: location.clone(),
                    size_bytes: *size_bytes,
                    row_count: None,
                    event_time: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
                })
                .collect();
            let plan = hot_file_scan(
                source,
                hot_files,
                &HotObjects::Warehouse(Arc::clone(&self.warehouse)),
                &self.schema,
                Some("ts"),
                &Arc::new(OracleSessionShape::for_test().config_options()),
                self.max_partitions,
            )?;
            if let Some(indices) = projection {
                let exprs: Vec<(Arc<dyn datafusion::physical_expr::PhysicalExpr>, String)> =
                    indices
                        .iter()
                        .map(|&idx| {
                            let field = self.schema.field(idx);
                            (
                                Arc::new(Column::new(field.name(), idx))
                                    as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                                field.name().clone(),
                            )
                        })
                        .collect();
                return Ok(Arc::new(
                    datafusion::physical_plan::projection::ProjectionExec::try_new(exprs, plan)?,
                ));
            }
            Ok(plan)
        }
    }

    fn parity_schema() -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("engine_id", DataType::Int16, false),
            Field::new("width", DataType::Int16, false),
            Field::new("height", DataType::Int16, false),
            Field::new("event_date", DataType::Date32, false),
            Field::new("user_id", DataType::Int64, true),
            Field::new("url", DataType::Utf8, false),
            Field::new("phrase", DataType::Utf8, false),
        ]))
    }

    async fn write_parity_file(
        fixture: &ParityFixture,
        tenant: DataTenantId,
        rel_path: &str,
        base_ts: i64,
        rows: &[(Option<i64>, &str, &str)],
    ) -> (String, usize) {
        let schema = parity_schema();
        let n = rows.len();
        let ts: Vec<i64> = (0..n)
            .map(|i| base_ts + i64::try_from(i).expect("row index fits i64"))
            .collect();
        let engine_id: Vec<i16> = (0..n)
            .map(|i| i16::try_from(i % 4).expect("mod 4 fits i16"))
            .collect();
        let width: Vec<i16> = vec![1920; n];
        let height: Vec<i16> = vec![1080; n];
        let event_date: Vec<i32> = vec![16_000; n];
        let user_id: Vec<Option<i64>> = rows.iter().map(|(u, _, _)| *u).collect();
        let url: Vec<&str> = rows.iter().map(|(_, u, _)| *u).collect();
        let phrase: Vec<&str> = rows.iter().map(|(_, _, p)| *p).collect();

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
                Arc::new(Int16Array::from(engine_id)),
                Arc::new(Int16Array::from(width)),
                Arc::new(Int16Array::from(height)),
                Arc::new(Date32Array::from(event_date)),
                Arc::new(Int64Array::from(user_id)),
                Arc::new(StringArray::from(url)),
                Arc::new(StringArray::from(phrase)),
            ],
        )
        .expect("build batch");

        let mut writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            batch.schema_ref(),
            rel_path,
            VortexWriterOptions {
                time_column: Some("ts"),
                two_layer_compact: false,
                ..VortexWriterOptions::default()
            },
        )
        .expect("writer");
        writer.write(&batch).expect("write");
        let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish");
        let bytes = Bytes::from(raw_bytes);
        let size = bytes.len();
        fixture
            .warehouse
            .storage()
            .objects()
            .put(&ObjectPath::from(rel_path), bytes.into())
            .await
            .expect("put");
        (rel_path.to_owned(), size)
    }

    fn plan_metric_sum(plan: &dyn ExecutionPlan, metric_name: &str) -> u64 {
        let mut total = 0_u64;
        if let Some(metrics) = plan.metrics() {
            for m in metrics.iter() {
                if let MetricValue::Count { name, count } = m.value()
                    && name.as_ref() == metric_name
                {
                    total = total.saturating_add(count.value() as u64);
                }
            }
        }
        for child in plan.children() {
            total = total.saturating_add(plan_metric_sum(child.as_ref(), metric_name));
        }
        total
    }

    fn extract_str(arr: &dyn Array, row: usize) -> String {
        if let Some(a) = arr.as_any().downcast_ref::<StringArray>() {
            return a.value(row).to_owned();
        }
        if let Some(a) = arr.as_any().downcast_ref::<StringViewArray>() {
            return a.value(row).to_owned();
        }
        panic!("expected Utf8/Utf8View, got {:?}", arr.data_type());
    }

    fn collect_user_url_phrase_counts(
        batches: &[RecordBatch],
    ) -> Vec<(Option<i64>, String, String, i64)> {
        let mut out = Vec::new();
        for batch in batches {
            let users = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("Int64 user_id");
            let counts = batch
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("Int64 count");
            for row in 0..batch.num_rows() {
                let u = (!users.is_null(row)).then(|| users.value(row));
                out.push((
                    u,
                    extract_str(batch.column(1).as_ref(), row),
                    extract_str(batch.column(2).as_ref(), row),
                    counts.value(row),
                ));
            }
        }
        out
    }

    /// Class A (Plan Admission + Rejection): proves real Vortex SQL plans
    /// decline Q14/Q16/Q40/Q41 shapes back to parallel `VortexAggregateExec`,
    /// while admitting genuinely profitable multi-varlen `(Int64, Utf8, Utf8)`.
    #[tokio::test]
    async fn class_a_plan_admission_declines_q14_q16_q40_q41_to_vortex_agg_and_admits_composite() {
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();
        let file = write_parity_file(
            &fixture,
            tenant,
            "tenant/class_a.vortex",
            1_700_000_000_000_000,
            &[
                (Some(1), "u1", "p1"),
                (Some(1), "u1", "p1"),
                (Some(2), "u2", "p2"),
            ],
        )
        .await;

        let ctx = SessionContext::new();
        ctx.register_table(
            "t",
            Arc::new(MultiFileTable {
                schema: parity_schema(),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: vec![file],
                max_partitions: None,
            }),
        )
        .expect("register");

        // Unprofitable shapes MUST decline `FusedTwoPassTopKExec` and fall back
        // to `VortexAggregateExec`.
        for (label, sql) in [
            (
                "Q14",
                "SELECT engine_id, phrase, COUNT(*) AS c FROM t GROUP BY engine_id, phrase ORDER BY c DESC LIMIT 10",
            ),
            (
                "Q16",
                "SELECT user_id, phrase, COUNT(*) AS c FROM t GROUP BY user_id, phrase ORDER BY c DESC LIMIT 10",
            ),
            (
                "Q40",
                "SELECT user_id, event_date, COUNT(*) AS c FROM t GROUP BY user_id, event_date ORDER BY c DESC LIMIT 100 OFFSET 10",
            ),
            (
                "Q41",
                "SELECT width, height, COUNT(*) AS c FROM t GROUP BY width, height ORDER BY c DESC LIMIT 10000 OFFSET 10",
            ),
        ] {
            let plan = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = fuse_vortex_engine_plans(fuse_vortex_plans(plan));
            let display = format!("{}", displayable(fused.as_ref()).indent(true));
            assert!(
                !display.contains("FusedTwoPassTopKExec"),
                "{label} must decline FusedTwoPassTopKExec, got:\n{display}"
            );
            assert!(
                display.contains("VortexAggregateExec"),
                "{label} must fall back to parallel VortexAggregateExec, got:\n{display}"
            );
        }

        // Profitable multi-varlen shape MUST plan through `FusedTwoPassTopKExec`.
        let profitable_sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
                              FROM t \
                              GROUP BY user_id, url, phrase \
                              ORDER BY c DESC, user_id ASC \
                              LIMIT 2";
        let plan = ctx
            .sql(profitable_sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        let display = format!("{}", displayable(fused.as_ref()).indent(true));
        assert!(
            display.contains("FusedTwoPassTopKExec"),
            "profitable (Int64, Utf8, Utf8) shape must admit FusedTwoPassTopKExec, got:\n{display}"
        );
    }

    /// Class B (Live Multi-Worker Concurrency & Width-Invariance) + Class C
    /// (Zero-Fallback / Survivor-Only Decode Work-Counter Proofs): runs on a
    /// `multi_thread` Tokio runtime across `W = 1, 2, 4` on 4 real persisted
    /// Vortex files, asserting:
    /// - Identical Top-K output across `W = 1, 2, 4`.
    /// - Peak concurrent in-flight worker overlap `>= 2` at `W = 4`.
    /// - `pass1_projected_columns == 1`, `pass1_prepared_tiles > 0`,
    ///   `pass1_arrow_fallbacks == 0`.
    /// - `pass2_rows_rejected_before_string_decode > 0` AND
    ///   `pass2_decoded_composite_rows < total_rows` (proving survivor-only
    ///   Vortex `take` decoding on mixed spans!).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn class_b_and_c_parallel_widths_prepared_pass1_and_survivor_only_pass2() {
        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();

        let mut files = Vec::new();
        let mut total_rows = 0_u64;
        for f_idx in 0..4_i64 {
            // Shared winners across files: user 42 (count 8), user 7 (count 4), NULL (count 4).
            let mut rows: Vec<(Option<i64>, String, String)> = vec![
                (
                    Some(42),
                    "https://hot.example/a".to_owned(),
                    "hot_phrase".to_owned(),
                ),
                (
                    Some(42),
                    "https://hot.example/a".to_owned(),
                    "hot_phrase".to_owned(),
                ),
                (
                    Some(7),
                    "https://mid.example/b".to_owned(),
                    "mid_phrase".to_owned(),
                ),
                (
                    None,
                    "https://null.example/n".to_owned(),
                    "null_phrase".to_owned(),
                ),
            ];
            // 2048 unique non-linear losing singleton users per file so Vortex
            // encodes `user_id` with FastLanes BitPacked/FoR (`PreparedPrimitive`).
            for s in 0..2048_i64 {
                let uid = 10_000 + f_idx * 100_000 + ((s * 7919) % 50_003);
                rows.push((
                    Some(uid),
                    format!("https://loser.example/{uid}"),
                    format!("loser_phrase_{uid}"),
                ));
            }
            total_rows += rows.len() as u64;
            let borrowed: Vec<(Option<i64>, &str, &str)> = rows
                .iter()
                .map(|(u, url, p)| (*u, url.as_str(), p.as_str()))
                .collect();
            let file = write_parity_file(
                &fixture,
                tenant,
                &format!("tenant/class_bc_{f_idx}.vortex"),
                1_700_000_000_000_000 + f_idx * 1_000_000,
                &borrowed,
            )
            .await;
            files.push(file);
        }

        let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
                   FROM t \
                   GROUP BY user_id, url, phrase \
                   ORDER BY c DESC, user_id ASC \
                   LIMIT 3";

        let mut baseline_rows = None;
        for width in [1_usize, 2, 4] {
            let ctx = SessionContext::new();
            ctx.register_table(
                "t",
                Arc::new(MultiFileTable {
                    schema: parity_schema(),
                    warehouse: Arc::clone(&fixture.warehouse),
                    tenant,
                    files: files.clone(),
                    max_partitions: Some(width),
                }),
            )
            .expect("register");
            let plan = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = fuse_vortex_plans(plan);

            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            bind_plan_attempt_context(
                fused.as_ref(),
                Some(grant.cancellation.clone()),
                Some(Arc::clone(&pool)),
            );
            let task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(width),
                Arc::clone(&pool),
                grant,
            );
            let batches = collect(Arc::clone(&fused), task_ctx)
                .await
                .expect("execute");
            let rows = collect_user_url_phrase_counts(&batches);
            assert_eq!(
                rows,
                vec![
                    (
                        Some(42),
                        "https://hot.example/a".to_owned(),
                        "hot_phrase".to_owned(),
                        8
                    ),
                    (
                        Some(7),
                        "https://mid.example/b".to_owned(),
                        "mid_phrase".to_owned(),
                        4
                    ),
                    (
                        None,
                        "https://null.example/n".to_owned(),
                        "null_phrase".to_owned(),
                        4
                    ),
                ],
                "width W={width} must produce exact Top-K output"
            );
            if let Some(ref prev) = baseline_rows {
                assert_eq!(&rows, prev, "output must be width-invariant at W={width}");
            } else {
                baseline_rows = Some(rows);
            }

            // Class C hot-path work-counter proofs.
            assert_eq!(
                plan_metric_sum(fused.as_ref(), TWO_PASS_PASS1_PROJECTED_COLS_METRIC),
                1,
                "Pass 1 must project ONLY the single scalar column"
            );
            assert!(
                plan_metric_sum(fused.as_ref(), TWO_PASS_PASS1_PREPARED_TILES_METRIC) > 0,
                "Pass 1 must consume PreparedPrimitive tiles on Int64 scalar key"
            );
            assert_eq!(
                plan_metric_sum(fused.as_ref(), TWO_PASS_PASS1_ARROW_FALLBACKS_METRIC),
                0,
                "Pass 1 must have zero Arrow fallbacks on prepared Int64 column"
            );
            let rejected_before_decode =
                plan_metric_sum(fused.as_ref(), TWO_PASS_PASS2_REJECTED_BEFORE_DECODE_METRIC);
            let decoded_composite =
                plan_metric_sum(fused.as_ref(), TWO_PASS_PASS2_DECODED_COMPOSITE_ROWS_METRIC);
            assert!(
                rejected_before_decode > 8_000,
                "Pass 2 must reject >8000 singleton rows before string decode, got {rejected_before_decode}"
            );
            assert!(
                decoded_composite < 64 && decoded_composite + rejected_before_decode == total_rows,
                "Pass 2 must decode ONLY surviving composite rows via Vortex take (decoded={decoded_composite}, rejected={rejected_before_decode}, total={total_rows})"
            );
            assert!(plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC) > 0);
            assert!(plan_metric_sum(fused.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC) > 0);

            if width == 4 {
                let peak_overlap =
                    plan_metric_sum(fused.as_ref(), TWO_PASS_PEAK_CONCURRENT_WORKERS_METRIC);
                assert!(
                    peak_overlap >= 2,
                    "W=4 on multi_thread runtime across 4 files must overlap >= 2 concurrent workers, got {peak_overlap}"
                );
            }
            assert_eq!(pool.reserved(), 0, "pool must settle to 0 after completion");
        }
    }

    /// Class B/D coordinator lifecycle proof: verifies `run_parallel_morsel_workers`
    /// runs workers concurrently with synchronized barrier overlap AND on
    /// in-flight worker error/OOM aborts AND drains every sibling holding a live
    /// [`FusedReservation`] BEFORE returning so `pool.reserved() == 0`
    /// immediately on return.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn class_d_in_flight_sibling_abort_drains_live_reservations_before_return() {
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();
        let mut files = Vec::new();
        for f_idx in 0..2_i64 {
            let file = write_parity_file(
                &fixture,
                tenant,
                &format!("tenant/class_d_abort_{f_idx}.vortex"),
                1_700_000_000_000_000 + f_idx * 1_000,
                &[(Some(f_idx), "u", "p")],
            )
            .await;
            files.push(file);
        }

        let ctx = SessionContext::new();
        ctx.register_table(
            "t",
            Arc::new(MultiFileTable {
                schema: parity_schema(),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files,
                max_partitions: Some(2),
            }),
        )
        .expect("register");
        let plan = ctx
            .sql("SELECT user_id, url, phrase, COUNT(*) AS c FROM t GROUP BY user_id, url, phrase ORDER BY c DESC, user_id ASC LIMIT 1")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        let two_pass = fused
            .downcast_ref::<FusedTwoPassTopKExec>()
            .expect("FusedTwoPassTopKExec");

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let barrier = Arc::new(Barrier::new(2));
        let live_workers = Arc::new(AtomicUsize::new(0));

        let err = run_parallel_morsel_workers::<(), _, _, _>(
            two_pass.file_scan_config(),
            2,
            |worker_idx, _seed, _sched| {
                let pool = Arc::clone(&pool);
                let barrier = Arc::clone(&barrier);
                let live_workers = Arc::clone(&live_workers);
                async move {
                    let mut res = FusedReservation::new(format!("sibling_{worker_idx}"), &pool);
                    res.sync_exact(4096)?;
                    live_workers.fetch_add(1, AtomicOrdering::AcqRel);
                    // Synchronize both workers so BOTH hold live 4 KiB reservations
                    // concurrently before worker 0 fails.
                    barrier.wait().await;
                    if worker_idx == 0 {
                        return Err(DataFusionError::ResourcesExhausted(
                            "injected in-flight OOM".to_owned(),
                        ));
                    }
                    // Sibling stays parked holding its live reservation until aborted.
                    std::future::pending::<()>().await;
                    drop(res);
                    Ok(())
                }
            },
            |(), ()| Ok(()),
        )
        .await
        .expect_err("injected OOM must fail coordinator");

        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        assert_eq!(live_workers.load(AtomicOrdering::Acquire), 2);
        // Immediate check right after return (no sleep!): abort+drain must have
        // dropped the sibling's 4 KiB reservation before returning.
        assert_eq!(
            pool.reserved(),
            0,
            "abort+drain must release all sibling reservations before returning"
        );

        // Second sub-test: in-flight `CancellationToken` cancellation while BOTH
        // workers hold live 4 KiB reservations behind a synchronized barrier.
        let cancel_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let cancel_barrier = Arc::new(Barrier::new(2));
        let cancel_token = CancellationToken::new();
        let cancel_err = run_parallel_morsel_workers::<(), _, _, _>(
            two_pass.file_scan_config(),
            2,
            |worker_idx, _seed, _sched| {
                let pool = Arc::clone(&cancel_pool);
                let barrier = Arc::clone(&cancel_barrier);
                let token = cancel_token.clone();
                async move {
                    let mut res =
                        FusedReservation::new(format!("cancel_sibling_{worker_idx}"), &pool);
                    res.sync_exact(4096)?;
                    barrier.wait().await;
                    if worker_idx == 0 {
                        token.cancel();
                    }
                    token.cancelled().await;
                    drop(res);
                    Err(DataFusionError::Execution("query cancelled".to_owned()))
                }
            },
            |(), ()| Ok(()),
        )
        .await
        .expect_err("in-flight cancellation must return Err");
        assert!(
            cancel_err.to_string().contains("cancelled"),
            "expected cancellation error, got {cancel_err}"
        );
        assert_eq!(
            cancel_pool.reserved(),
            0,
            "in-flight cancellation must release all sibling reservations before returning"
        );
    }

    /// Class D (Phase-specific Pass-1 and Pass-2 tight-pool OOM):
    /// proves that a 64 B pool fails specifically in Pass 1 (`admitted_keys == 0`)
    /// while a 4 KiB pool completes Pass 1 (`admitted_keys > 0`) and fails
    /// specifically in Pass 2 after live allocations occur, settling
    /// `pool.reserved() == 0` in both cases.
    #[tokio::test]
    async fn class_d_pass1_and_pass2_oom_and_cancellation_release_all_bytes() {
        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();
        // 1 repeated user (uid=1) fanning out into 200 distinct composite strings
        // so Pass 1 is tiny (1 key) while Pass 2 exceeds a 4 KiB pool.
        let mut rows: Vec<(Option<i64>, String, String)> = Vec::with_capacity(201);
        for i in 0..200_i64 {
            rows.push((
                Some(1),
                format!("https://pass2-oom.example/url_{i:04}"),
                format!("pass2_oom_phrase_{i:04}"),
            ));
        }
        let borrowed: Vec<(Option<i64>, &str, &str)> = rows
            .iter()
            .map(|(u, url, p)| (*u, url.as_str(), p.as_str()))
            .collect();
        let file = write_parity_file(
            &fixture,
            tenant,
            "tenant/class_d_p2.vortex",
            1_700_000_000_000_000,
            &borrowed,
        )
        .await;

        let ctx = SessionContext::new();
        ctx.register_table(
            "t",
            Arc::new(MultiFileTable {
                schema: parity_schema(),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: vec![file],
                max_partitions: Some(1),
            }),
        )
        .expect("register");
        let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
                   FROM t \
                   GROUP BY user_id, url, phrase \
                   ORDER BY c DESC, user_id ASC \
                   LIMIT 5";
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused_p1 = fuse_vortex_plans(Arc::clone(&plan));
        let fused_p2 = fuse_vortex_plans(plan);

        // 1. Tight Pass-1 pool (64 B): fails in Pass 1 BEFORE admission completes.
        let p1_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64));
        let p1_grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        bind_plan_attempt_context(
            fused_p1.as_ref(),
            Some(p1_grant.cancellation.clone()),
            Some(Arc::clone(&p1_pool)),
        );
        let p1_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(1),
            Arc::clone(&p1_pool),
            p1_grant,
        );
        let p1_res = collect(Arc::clone(&fused_p1), p1_ctx).await;
        assert!(matches!(
            p1_res,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(
            plan_metric_sum(fused_p1.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC),
            0,
            "64 B pool must fail inside Pass 1 before recording admitted keys"
        );
        assert_eq!(p1_pool.reserved(), 0);

        // 2. Tight Pass-2 pool (12 KiB): Pass 1 (8 KiB tile scratch + key table)
        //    completes (`admitted_keys > 0`), Pass 2 OOMs after live allocations
        //    and settles to 0.
        let p2_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(12 * 1024));
        let p2_grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        bind_plan_attempt_context(
            fused_p2.as_ref(),
            Some(p2_grant.cancellation.clone()),
            Some(Arc::clone(&p2_pool)),
        );
        let p2_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(1),
            Arc::clone(&p2_pool),
            p2_grant,
        );
        let p2_res = collect(Arc::clone(&fused_p2), p2_ctx).await;
        assert!(matches!(
            p2_res,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert!(
            plan_metric_sum(fused_p2.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC) > 0,
            "12 KiB pool must complete Pass 1 (`admitted_keys > 0`) and fail inside Pass 2"
        );
        assert_eq!(p2_pool.reserved(), 0);
    }

    /// Class C direct-Arrow counter proof: verifies that already-decoded
    /// `VortexScanBatch::Arrow` batches with mixed admitted/rejected rows record
    /// `pass2_decoded_composite_rows == rb.num_rows()` and
    /// `pass2_rejected_before_decode == 0` while aggregating only admitted rows.
    #[tokio::test]
    async fn class_c_direct_arrow_pass2_records_decoded_without_rejected_before_decode() {
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();
        let file = write_parity_file(
            &fixture,
            tenant,
            "tenant/class_c_arrow.vortex",
            1_700_000_000_000_000,
            &[(Some(1), "u1", "p1")],
        )
        .await;
        let ctx = SessionContext::new();
        ctx.register_table(
            "t",
            Arc::new(MultiFileTable {
                schema: parity_schema(),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: vec![file],
                max_partitions: Some(1),
            }),
        )
        .expect("register");
        let plan = ctx
            .sql("SELECT user_id, url, phrase, COUNT(*) AS c FROM t GROUP BY user_id, url, phrase ORDER BY c DESC, user_id ASC LIMIT 1")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        let two_pass = fused
            .downcast_ref::<FusedTwoPassTopKExec>()
            .expect("FusedTwoPassTopKExec");

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let admission = CompactAdmitSet::I64(
            FlatU64AdmitSet::try_from_keys(
                vec![42_i64.cast_unsigned()],
                false,
                3,
                FusedReservation::new("arrow_test_admit", &pool),
            )
            .expect("admit"),
        );

        let metrics = ExecutionPlanMetricsSet::new();
        let diag = TwoPassDiagCounters {
            admitted_keys: MetricBuilder::new(&metrics).counter(TWO_PASS_ADMITTED_KEYS_METRIC, 0),
            eliminated_rows: MetricBuilder::new(&metrics)
                .counter(TWO_PASS_ELIMINATED_ROWS_METRIC, 0),
            pass1_projected_columns: MetricBuilder::new(&metrics)
                .counter(TWO_PASS_PASS1_PROJECTED_COLS_METRIC, 0),
            pass1_prepared_tiles: MetricBuilder::new(&metrics)
                .counter(TWO_PASS_PASS1_PREPARED_TILES_METRIC, 0),
            pass1_arrow_fallbacks: MetricBuilder::new(&metrics)
                .counter(TWO_PASS_PASS1_ARROW_FALLBACKS_METRIC, 0),
            pass2_rejected_before_decode: MetricBuilder::new(&metrics)
                .counter(TWO_PASS_PASS2_REJECTED_BEFORE_DECODE_METRIC, 0),
            pass2_decoded_composite_rows: MetricBuilder::new(&metrics)
                .counter(TWO_PASS_PASS2_DECODED_COMPOSITE_ROWS_METRIC, 0),
            peak_concurrent_workers_metric: MetricBuilder::new(&metrics)
                .counter(TWO_PASS_PEAK_CONCURRENT_WORKERS_METRIC, 0),
            in_flight_workers: Arc::new(AtomicUsize::new(0)),
            peak_concurrent_workers: Arc::new(AtomicUsize::new(0)),
        };

        // Build a 5-row Arrow batch matching `two_pass.spec.raw_schema` with 2
        // admitted rows (uid=42) and 3 rejected rows (uid=1,2,3).
        let raw_cols: Vec<ArrayRef> = two_pass
            .spec
            .raw_schema
            .fields()
            .iter()
            .map(|f| -> ArrayRef {
                match f.name().as_str() {
                    "user_id" => Arc::new(Int64Array::from(vec![42, 1, 42, 2, 3])),
                    "url" => Arc::new(StringArray::from(vec!["u", "x", "u", "y", "z"])),
                    "phrase" => Arc::new(StringArray::from(vec!["p", "a", "p", "b", "c"])),
                    "ts" => Arc::new(
                        TimestampMicrosecondArray::from(vec![1, 2, 3, 4, 5]).with_timezone("UTC"),
                    ),
                    "engine_id" | "width" | "height" => {
                        Arc::new(Int16Array::from(vec![1, 1, 1, 1, 1]))
                    }
                    "event_date" => Arc::new(Date32Array::from(vec![1, 1, 1, 1, 1])),
                    other => panic!("unexpected field {other}"),
                }
            })
            .collect();
        let rb = RecordBatch::try_new(Arc::clone(&two_pass.spec.raw_schema), raw_cols)
            .expect("build arrow batch");

        let mut table =
            CompositeGroupTable::try_new(&two_pass.spec.group_scan_cols, &pool).expect("table");
        let mut aux_reservation = FusedReservation::new("arrow_test_aux", &pool);
        let mut scratch = ScalarTileScratch::default();
        let mut admitted_rows = Vec::new();
        let mut exec_ctx = two_pass
            .spec
            .vortex_source
            .vortex_session()
            .create_execution_ctx();
        let mut bctx = Pass2BatchCtx {
            spec: &two_pass.spec,
            admission: &admission,
            table: &mut table,
            aux_reservation: &mut aux_reservation,
            scratch: &mut scratch,
            admitted_rows: &mut admitted_rows,
            ctx: &mut exec_ctx,
            cancel: None,
            diag: Some(&diag),
        };
        consume_pass2_scan_batch(VortexScanBatch::Arrow(rb), &mut bctx).expect("consume arrow");

        assert_eq!(diag.pass2_decoded_composite_rows.value(), 5);
        assert_eq!(diag.pass2_rejected_before_decode.value(), 0);
        assert_eq!(table.len(), 1);
        assert_eq!(table.counts[0], 2);
        drop(admitted_rows);
        drop(scratch);
        drop(aux_reservation);
        drop(table);
        drop(admission);
        assert_eq!(pool.reserved(), 0);
    }
}
