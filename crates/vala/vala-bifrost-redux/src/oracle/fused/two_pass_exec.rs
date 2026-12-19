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

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::{self, Debug, Formatter};
use std::future::Future;
use std::mem::size_of;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryBuilder, BinaryViewArray, BinaryViewBuilder, BooleanArray,
    BooleanBuilder, Date32Array, Date64Array, Float32Array, Float64Array, Int8Array, Int16Array,
    Int32Array, Int64Array, LargeBinaryArray, LargeBinaryBuilder, LargeStringArray,
    LargeStringBuilder, RecordBatch, StringArray, StringBuilder, StringViewArray,
    StringViewBuilder, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
use datafusion::common::hash_utils::LocalByteHasher;
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::physical_plan::{FileScanConfig, FileSource};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};
use datafusion::physical_expr::{EquivalenceProperties, LexOrdering, PhysicalExpr};
use datafusion::physical_expr_common::binary_view_map::FlatTagTable;
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::metrics::{
    BaselineMetrics, ExecutionPlanMetricsSet, MetricBuilder, MetricsSet,
};
#[cfg(test)]
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use object_store::ObjectStore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::bool::BoolArrayExt as _;
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::runend::{RunEndArrayExt as _, RunEndArraySlotsExt as _};
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{
    BoolArray, Dict, ExtensionArray, PrimitiveArray, RunEnd, StructArray, VarBinView,
    VarBinViewArray,
};
use vortex::array::validity::Validity;
use vortex::array::{
    ArrayRef as VortexArrayRef, ExecutionCtx, IntoArray as _, VortexSessionExecute as _,
};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{
    FL_CHUNK_SIZE, FastLanesChunkUnpack, PreparedPrimitive, PrimitiveTileScratch, TileValidity,
};
use vortex_datafusion::{VortexScanBatch, VortexSource};

use super::admission::{
    CompactAdmitSet, FlatBoolAdmitSet, FlatBytesAdmitSet, FlatU64AdmitSet, SecondaryScalarOrder,
    TWO_PASS_ADMITTED_KEYS_METRIC, TWO_PASS_DECLINED_METRIC, TWO_PASS_ELIMINATED_ROWS_METRIC,
    TwoPassAdmissionSpec, estimate_flat_tag_table_bytes, mix_u64,
};
use super::aggregate::update::{SignedTileInt, UnsignedTileInt};
use super::dictionary::countwalk::{DictRegistry, DictValuesSlice};
use super::distinct_exec::spec::RiderColSpec;
use super::keys::strings::{
    HashedStringKey, INLINE_STR_MAX, NULL_KEY_HASH, STRING_ARENA_SLAB_BYTES, StringArena,
};
use super::memory::{
    CancelOnDropGuard, FusedReservation, RetainedBatchStream, abort_and_drain_join_set,
};
use super::merge::{RiderKind, RiderState};
use super::top_k::{BorrowedSortVal, StreamingTopK, TopKSortCol, TopKSpec};
use super::work_diagnostics_enabled;
use crate::oracle::profile::{
    BYTES_READ_METRIC, FILES_OPENED_METRIC, FULL_STRING_FALLBACK_ROWS_METRIC,
    GENERIC_DECODE_SPANS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
};
use crate::oracle::vortex_engine::agg_state::{AccSlot, AggKind};
use crate::oracle::vortex_engine::german_str::StrStore;
use crate::oracle::vortex_engine::morsel::{Morsel, MorselScheduler, file_scanned_bytes};
use crate::oracle::vortex_engine::vector::{
    peel_chunked_and_slice, resolve_arrow_dict_entry, slice_validity, unwrap_prim_extension,
    unwrap_shared,
};
use crate::oracle::vortex_scan::prepared_lanes::df_vortex_err;
use crate::resources::memory::RegionDepot;
use crate::storage::dictionary::hash::BYTE_HASHER_SEED;
use crate::storage::dictionary::onpair::varbinview_bytes_at;
use crate::storage::file_cache::extract_retained_flat_dict;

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
    generic_decode_spans: datafusion::physical_plan::metrics::Count,
    full_string_fallback_rows: datafusion::physical_plan::metrics::Count,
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
    /// Emits ordinary scalar rider aggregate `idx` from
    /// [`FusedTwoPassTopKSpec::riders`].
    Rider(usize),
}

/// Fast native integer evaluation kernel for computed two-pass group columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TwoPassComputedKernel {
    /// `date_part('second' | 'minute' | 'hour', to_timestamp_seconds(col))`
    /// evaluated as `(ts.div_euclid(unit_sec)).rem_euclid(modulus)`.
    TimestampSecondsPart {
        /// Divisor in seconds (`1`, `60`, or `3600`).
        unit_sec: i64,
        /// Modulus (`60` or `24`).
        modulus: i64,
    },
    /// `date_trunc('second' | 'minute' | 'hour' | 'day', to_timestamp_seconds(col))`
    /// evaluated as `ts.div_euclid(step_sec) * step_sec`.
    TimestampSecondsTrunc {
        /// Truncation step in seconds (`1`, `60`, `3600`, or `86400`).
        step_sec: i64,
    },
}

/// Specification of a proven-infallible computed `GROUP BY` column evaluated
/// ONLY on Pass-2 surviving rows of [`FusedTwoPassTopKExec`].
#[derive(Clone)]
pub(crate) struct TwoPassComputedGroupCol {
    /// Rewritten expression over 1-column [`Self::input_schema`] (`Column(0)`).
    pub(crate) expr: Arc<dyn PhysicalExpr>,
    /// Single-column input schema matching the underlying raw scan field.
    pub(crate) input_schema: SchemaRef,
    /// Exact output Arrow type produced by [`Self::expr`].
    pub(crate) output_dt: DataType,
    /// Optional native timestamp arithmetic fast path.
    pub(crate) native_kernel: Option<TwoPassComputedKernel>,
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
    /// Optional Pass-2 computed expression per `GROUP BY` column (`len == 0`
    /// means all identity columns).
    pub(crate) group_computed_cols: Vec<Option<TwoPassComputedGroupCol>>,
    /// Index into [`Self::group_scan_cols`] for the pass-1 scalar key column.
    pub(crate) scalar_group_pos: usize,
    /// Ordinary scalar rider aggregates (`COUNT`, `SUM`, `AVG`, `MIN`, `MAX`)
    /// accumulated ONLY in Pass 2 on surviving rows (never projected in Pass 1).
    pub(crate) riders: Vec<RiderColSpec>,
    /// Validated restricted two-pass admission specification.
    pub(crate) admission_spec: TwoPassAdmissionSpec,
    /// Maps each output column in [`Self::output_schema`] to a group column,
    /// `COUNT(*)`, or a rider aggregate.
    pub(crate) output_col_map: Vec<TwoPassOutputCol>,
    /// Exact Arrow output schema emitted by this operator.
    pub(crate) output_schema: SchemaRef,
    /// Output sort ordering preserved on [`Self::output_schema`].
    pub(crate) output_ordering: Option<LexOrdering>,
    /// Whether [`Self::vortex_source`] carries a pushed-down filter predicate.
    pub(crate) has_filter: bool,
}

impl FusedTwoPassTopKSpec {
    /// Returns the optional computed expression definition for group position `pos`.
    #[inline]
    pub(crate) fn group_computed_col(&self, pos: usize) -> Option<&TwoPassComputedGroupCol> {
        self.group_computed_cols.get(pos).and_then(Option::as_ref)
    }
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
            .field("riders", &self.spec.riders.len())
            .field("has_filter", &self.spec.has_filter)
            .finish_non_exhaustive()
    }
}

impl DisplayAs for FusedTwoPassTopKExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "FusedTwoPassTopKExec: limit={}, offset={}, group_cols={}, riders={}, filter={}",
            self.spec.admission_spec.limit(),
            self.spec.admission_spec.offset(),
            self.spec.group_scan_cols.len(),
            self.spec.riders.len(),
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
        if partition != 0 {
            return Err(DataFusionError::Internal(format!(
                "FusedTwoPassTopKExec partition {partition} out of bounds for 1 partition"
            )));
        }

        let spec = Arc::clone(&self.spec);
        let schema = Arc::clone(&spec.output_schema);
        let baseline = BaselineMetrics::new(&self.metrics, partition);
        let diag_enabled = work_diagnostics_enabled();
        let diag_metrics = diag_enabled.then(|| TwoPassDiagCounters {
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
            generic_decode_spans: MetricBuilder::new(&self.metrics)
                .counter(GENERIC_DECODE_SPANS_METRIC, partition),
            full_string_fallback_rows: MetricBuilder::new(&self.metrics)
                .counter(FULL_STRING_FALLBACK_ROWS_METRIC, partition),
            peak_concurrent_workers_metric: MetricBuilder::new(&self.metrics)
                .counter(TWO_PASS_PEAK_CONCURRENT_WORKERS_METRIC, partition),
            in_flight_workers: Arc::new(AtomicUsize::new(0)),
            peak_concurrent_workers: Arc::new(AtomicUsize::new(0)),
        });
        let substrate = TwoPassSubstrateMetrics {
            files_opened: MetricBuilder::new(&self.metrics).counter(FILES_OPENED_METRIC, partition),
            scans_built: MetricBuilder::new(&self.metrics).counter(SCANS_BUILT_METRIC, partition),
            segments_scanned: MetricBuilder::new(&self.metrics)
                .counter(SEGMENTS_SCANNED_METRIC, partition),
            bytes_read: MetricBuilder::new(&self.metrics).counter(BYTES_READ_METRIC, partition),
            input_rows: MetricBuilder::new(&self.metrics).counter("input_rows", partition),
        };

        let fut = async move {
            let _timer = baseline.elapsed_compute().timer();
            let (batch, output_reservation) =
                execute_two_pass_top_k(spec, context, diag_metrics, substrate).await?;
            baseline.record_output(batch.num_rows());
            Ok((batch, output_reservation))
        };

        Ok(Box::pin(RetainedBatchStream::from_single_optional(
            schema, fut,
        )))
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

/// Bitmask for polling cancellation every 4,096 iterations inside synchronous
/// merge, finalization, selection, and Arrow ingestion loops.
const CANCEL_POLL_MASK: usize = 4095;

/// Target working-set bytes per Pass-2 owner partition (`512 KiB`) used to
/// size Pass-2 partition fanout from estimated memory rather than raw thread
/// count.
const TARGET_OWNER_PARTITION_BYTES: usize = 512 * 1024;

/// Default maximum distinct composite groups merged into a single Pass-2 owner
/// table before triggering recursive 8-way hash-bit splitting.
const DEFAULT_OWNER_MERGE_GROUP_LIMIT: usize = 65_536;

/// Fanout of each recursive Pass-2 owner partition split (`8`-way, consuming 3
/// hash bits per recursion level).
const OWNER_SPLIT_FANOUT: usize = 8;

/// Lowest bit position reserved for recursive Pass-2 owner splitting (above
/// `partition_for_hash` bits `18..30` and below `FlatTagTable` H2 bits
/// `57..64`).
const OWNER_SPLIT_BASE_SHIFT: u32 = 30;

/// Maximum recursive 8-way split depth (`8 * 3 = 24` bits, bits `30..54`).
const MAX_OWNER_SPLIT_DEPTH: u8 = 8;

/// Target L2-resident partition byte budget (`512 KiB`) for Pass-1 bare
/// primitive key scatter (`i64` / `u64`).
const PASS1_L2_PARTITION_TARGET_BYTES: usize = 512 * 1024;

/// Maximum radix partition count for Pass-1 bare primitive key scatter
/// (`2,048` partitions keeps 100M 8-byte keys at ~50K keys / ~400 KiB per
/// partition so each merge worker's reusable open-addressed table stays
/// L2-resident).
const PASS1_MAX_PRIM_PARTITIONS: usize = 2048;

/// Computes the disjoint owner partition count for Pass-1 parallel workers
/// (`1` when single-worker so there is zero partitioning overhead, power-of-two
/// scaling with `worker_count` when multi-worker).
#[inline]
#[must_use]
fn owner_partition_count(worker_count: usize) -> usize {
    if worker_count <= 1 {
        1
    } else {
        worker_count.next_power_of_two()
    }
}

/// Estimates Pass-1 input row count from `file_scan_config` statistics,
/// falling back to a conservative byte-size estimate when row statistics are
/// absent.
#[must_use]
fn estimate_pass1_input_rows(file_scan_config: &FileScanConfig) -> Option<usize> {
    let stats = file_scan_config.statistics();
    if let Some(&rows) = stats.num_rows.get_value() {
        return Some(rows);
    }
    let total_bytes: u64 = file_scan_config
        .file_groups
        .iter()
        .flat_map(|g| g.files().iter())
        .map(|f| f.object_meta.size)
        .sum();
    if total_bytes > 0 {
        Some(
            usize::try_from(total_bytes / 16)
                .unwrap_or(usize::MAX)
                .max(1),
        )
    } else {
        None
    }
}

/// Computes the L2-cache-sized radix partition count for Pass-1 bare primitive
/// (`i64` / `u64`) key scatter from `worker_count` and `estimated_rows`:
/// `next_power_of_two(ceil(estimated_rows * 8 / 512 KiB))` clamped to
/// `[owner_partition_count(worker_count), 2048]`.
#[inline]
#[must_use]
fn pass1_prim_partition_count(worker_count: usize, estimated_rows: Option<usize>) -> usize {
    let min_parts = owner_partition_count(worker_count);
    let max_parts = PASS1_MAX_PRIM_PARTITIONS.max(min_parts);
    let Some(rows) = estimated_rows else {
        return min_parts;
    };
    let est_parts = rows
        .saturating_mul(size_of::<u64>())
        .div_ceil(PASS1_L2_PARTITION_TARGET_BYTES)
        .max(1)
        .next_power_of_two();
    est_parts.clamp(min_parts, max_parts)
}

/// Computes the Pass-2 owner partition fanout from estimated working-set size
/// (derived from Pass-1 `admitted_key_count`, `num_group_cols`, and
/// `retention_bound`), scaling freely up to `worker_count.next_power_of_two()`
/// for large working sets while keeping tiny working sets compact.
#[inline]
#[must_use]
fn pass2_owner_partition_count(
    worker_count: usize,
    admitted_key_count: usize,
    num_group_cols: usize,
    num_riders: usize,
    retention_bound: usize,
) -> usize {
    if worker_count <= 1 {
        return 1;
    }
    let est_groups = admitted_key_count.max(retention_bound).max(1);
    let est_bytes_per_group = 64usize
        .saturating_add(num_group_cols.saturating_mul(24))
        .saturating_add(num_riders.saturating_mul(size_of::<RiderState>()));
    let est_working_set = est_groups.saturating_mul(est_bytes_per_group);
    let mem_parts = est_working_set
        .div_ceil(TARGET_OWNER_PARTITION_BYTES)
        .max(1)
        .next_power_of_two();
    mem_parts.min(worker_count.next_power_of_two()).max(1)
}

/// Maps a raw 64-bit primitive key to a disjoint Pass-1 owner partition using
/// a single Fibonacci multiply-shift so workers scatter raw keys without
/// running `mix_u64` or probing a hash table.
#[inline]
#[must_use]
const fn partition_for_raw_key(raw_key: u64, part_mask: usize) -> usize {
    ((raw_key.wrapping_mul(0x9e37_79b9_7f4a_7c15)) >> 48) as usize & part_mask
}

/// Maps a 64-bit key hash to a disjoint owner partition in `0..=part_mask`
/// using middle hash bits (`18..30`) disjoint from `FlatTagTable`'s low bucket
/// bits, top 7-bit H2 control tags, and recursive split bits (`30..54`).
#[inline]
#[must_use]
const fn partition_for_hash(hash: u64, part_mask: usize) -> usize {
    if part_mask == 0 {
        0
    } else {
        ((hash >> 18) as usize) & part_mask
    }
}

/// Returns `true` when `hash` belongs to the recursive Pass-2 owner
/// sub-partition identified by `(split_depth, split_path)`.
#[inline]
#[must_use]
const fn hash_matches_split_path(hash: u64, split_depth: u8, split_path: u64) -> bool {
    if split_depth == 0 {
        return true;
    }
    let mut d = 0u8;
    while d < split_depth {
        let shift = OWNER_SPLIT_BASE_SHIFT + (d as u32) * 3;
        let expected_shift = ((split_depth - 1 - d) as u32) * 3;
        let expected = (split_path >> expected_shift) & 7;
        let actual = (hash >> shift) & 7;
        if actual != expected {
            return false;
        }
        d += 1;
    }
    true
}

/// Derives a child [`CancellationToken`] from `parent` (or creates a fresh
/// standalone token when `parent` is `None`) so the first sibling worker or
/// owner failure cancels all peer tasks promptly even inside synchronous loops.
#[inline]
#[must_use]
fn child_cancel_token(parent: Option<&CancellationToken>) -> CancellationToken {
    match parent {
        Some(token) => token.child_token(),
        None => CancellationToken::new(),
    }
}

/// Returns `true` when `dt` is a supported scalar or composite group key type
/// for [`FusedTwoPassTopKExec`].
///
/// Arrow schema-level [`DataType::Dictionary`] columns are declined at planner
/// admission (Vortex's internal dictionary encoding on logical `Utf8` columns
/// still presents `DataType::Utf8` in the Arrow schema and remains supported).
#[must_use]
pub(crate) fn is_supported_two_pass_key_type(dt: &DataType) -> bool {
    matches!(
        dt,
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

/// Drains a [`JoinSet`] of parallel workers or partition owners. On the first
/// error or panic, cancels `child_cancel` (interrupting synchronous loops at
/// the next 4,096-entry poll), drops already-collected results, and calls
/// [`abort_and_drain_join_set`] so every sibling [`FusedReservation`] settles
/// to zero before returning.
///
/// # Errors
///
/// Returns the first task, panic, or cancellation [`DataFusionError`] after
/// cancelling, aborting, and draining all sibling tasks.
async fn drain_join_set_with_cancel<Res>(
    join_set: &mut JoinSet<DataFusionResult<Res>>,
    child_cancel: &CancellationToken,
    capacity: usize,
    panic_context: &str,
) -> DataFusionResult<Vec<Res>>
where
    Res: Send + 'static,
{
    let mut results = Vec::with_capacity(capacity);
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(item)) => {
                results.push(item);
            }
            Ok(Err(err)) => {
                child_cancel.cancel();
                drop(results);
                abort_and_drain_join_set(join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                child_cancel.cancel();
                drop(results);
                abort_and_drain_join_set(join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "{panic_context}: {join_err}"
                )));
            }
        }
    }

    Ok(results)
}

/// Pops up to `target_partitions` seed morsels BEFORE spawning (`W = seeds.len()`),
/// pre-admits [`MorselScheduler`]'s scheduling vectors plus seed storage against
/// `pool` via [`MorselScheduler::try_new_reserved`] and retains that reservation
/// through worker completion, spawns `W` parallel workers with a shared child
/// [`CancellationToken`] guarded by [`CancelOnDropGuard`], and collects all
/// worker results via [`drain_join_set_with_cancel`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `pool` cannot admit the
/// scheduling vectors and seed storage before worker startup, or the first
/// worker, panic, or cancellation [`DataFusionError`] after cancelling,
/// aborting, and draining all sibling tasks.
async fn collect_parallel_morsel_workers<Res, PartFn, SpawnFn, Fut>(
    file_scan_config: &FileScanConfig,
    target_partitions: usize,
    pool: &Arc<dyn MemoryPool>,
    parent_cancel: Option<&CancellationToken>,
    partition_count_fn: PartFn,
    mut spawn_worker: SpawnFn,
) -> DataFusionResult<(usize, Vec<Res>)>
where
    Res: Send + 'static,
    PartFn: FnOnce(usize) -> usize,
    SpawnFn: FnMut(usize, usize, Morsel, Arc<MorselScheduler>, CancellationToken) -> Fut,
    Fut: Future<Output = DataFusionResult<Res>> + Send + 'static,
{
    let max_workers = target_partitions.max(1);
    let mut scheduler_reservation = FusedReservation::new("FusedTwoPassTopK::scheduler", pool);
    let seed_bytes = max_workers.saturating_mul(size_of::<Morsel>());
    let scheduler = Arc::new(MorselScheduler::try_new_per_file_reserved(
        file_scan_config,
        max_workers,
        seed_bytes,
        &mut scheduler_reservation,
    )?);

    let mut seeds = Vec::with_capacity(max_workers);
    for _ in 0..max_workers {
        let Some(m) = scheduler.pop_pilot() else {
            break;
        };
        seeds.push(m);
    }
    if seeds.is_empty() {
        return Ok((0, Vec::new()));
    }

    let worker_count = seeds.len();
    let num_partitions = partition_count_fn(worker_count).max(1);
    let child_cancel = child_cancel_token(parent_cancel);
    let _cancel_guard = CancelOnDropGuard(child_cancel.clone());

    let mut join_set: JoinSet<DataFusionResult<Res>> = JoinSet::new();
    for (worker_idx, seed) in seeds.into_iter().enumerate() {
        let fut = spawn_worker(
            worker_idx,
            num_partitions,
            seed,
            Arc::clone(&scheduler),
            child_cancel.clone(),
        );
        #[cfg(test)]
        {
            let worker_sched = Arc::clone(&scheduler);
            join_set.spawn(async move {
                let _worker_guard = worker_sched.enter_worker();
                fut.await
            });
        }
        #[cfg(not(test))]
        join_set.spawn(fut);
    }

    let results = drain_join_set_with_cancel(
        &mut join_set,
        &child_cancel,
        worker_count,
        "two-pass worker panicked",
    )
    .await?;
    drop(scheduler);
    drop(scheduler_reservation);
    Ok((num_partitions, results))
}

/// Runs disjoint partition owner tasks concurrently on a bounded pool of
/// `W = max_concurrency.max(1).min(tasks.len())` `spawn_blocking` tasks
/// claiming owner partitions dynamically from an [`AtomicUsize`] cursor.
///
/// Attaches [`CancelOnDropGuard`] to the shared child [`CancellationToken`] so
/// dropping the awaiting stream immediately cancels in-flight blocking workers,
/// and drains via [`drain_join_set_with_cancel`] (which uses
/// [`abort_and_drain_join_set`] on error/panic/cancel).
///
/// # Errors
///
/// Returns the first owner, panic, or cancellation [`DataFusionError`] after
/// cancelling, aborting, and draining all sibling owner tasks.
async fn run_parallel_owner_tasks<Res, Fut>(
    tasks: Vec<Fut>,
    max_concurrency: usize,
    parent_cancel: Option<&CancellationToken>,
) -> DataFusionResult<Vec<Res>>
where
    Res: Send + 'static,
    Fut: FnOnce(CancellationToken) -> DataFusionResult<Res> + Send + 'static,
{
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    let child_cancel = child_cancel_token(parent_cancel);
    let _cancel_guard = CancelOnDropGuard(child_cancel.clone());
    let num_tasks = tasks.len();
    let worker_count = max_concurrency.max(1).min(num_tasks);
    if worker_count == 1 {
        let mut out = Vec::with_capacity(num_tasks);
        for task in tasks {
            if child_cancel.is_cancelled() {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            out.push(task(child_cancel.clone())?);
        }
        return Ok(out);
    }

    let slots: Arc<Vec<std::sync::Mutex<Option<Fut>>>> = Arc::new(
        tasks
            .into_iter()
            .map(|t| std::sync::Mutex::new(Some(t)))
            .collect(),
    );
    let cursor = Arc::new(AtomicUsize::new(0));
    let mut join_set: JoinSet<DataFusionResult<Vec<Res>>> = JoinSet::new();
    for _ in 0..worker_count {
        let token = child_cancel.clone();
        let slots_ref = Arc::clone(&slots);
        let cursor_ref = Arc::clone(&cursor);
        join_set.spawn_blocking(move || {
            let mut local_results = Vec::new();
            loop {
                if token.is_cancelled() {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                let idx = cursor_ref.fetch_add(1, AtomicOrdering::Relaxed);
                let Some(slot) = slots_ref.get(idx) else {
                    break;
                };
                let task = slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
                    .expect("atomic cursor claims each owner task at most once");
                local_results.push(task(token.clone())?);
            }
            Ok(local_results)
        });
    }

    let worker_results = drain_join_set_with_cancel(
        &mut join_set,
        &child_cancel,
        worker_count,
        "two-pass owner merge panicked",
    )
    .await;
    // Drop `slots` explicitly so any unclaimed closures (and their owned shard
    // reservations) release immediately on error or cancellation.
    drop(slots);
    let mut flat = Vec::with_capacity(num_tasks);
    for chunk in worker_results? {
        flat.extend(chunk);
    }
    Ok(flat)
}

/// Builds the [`TopKSpec`] (`COUNT(*) DESC [, scalar_key ASC|DESC]`) for
/// bounded Pass-2 selection with retention `retention`.
fn build_two_pass_topk_spec(spec: &FusedTwoPassTopKSpec, retention: usize) -> TopKSpec {
    let num_key_cols = spec.group_scan_cols.len();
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
    TopKSpec {
        limit: retention,
        sort_cols,
    }
}

/// Substrate diagnostic counter handles emitted by [`FusedTwoPassTopKExec`].
#[derive(Clone, Default)]
struct TwoPassSubstrateMetrics {
    /// Storage files opened across Pass 1 and Pass 2 workers.
    files_opened: datafusion::physical_plan::metrics::Count,
    /// Physical scans built across Pass 1 and Pass 2 workers.
    scans_built: datafusion::physical_plan::metrics::Count,
    /// Column segments scanned across Pass 1 and Pass 2 workers.
    segments_scanned: datafusion::physical_plan::metrics::Count,
    /// Scheduled storage bytes scanned across Pass 1 and Pass 2 workers.
    bytes_read: datafusion::physical_plan::metrics::Count,
    /// Input rows scanned across Pass 1 workers.
    input_rows: datafusion::physical_plan::metrics::Count,
}

/// Executes Pass 1 (hash-partitioned parallel scalar-only `twopass_bare` +
/// parallel owner merge into compact `AdmitSet`) and Pass 2 (hash-partitioned
/// parallel scalar-probe-first survivor-only aggregation + parallel owner merge
/// with per-partition [`StreamingTopK`] that drops each full group table
/// immediately before final output emission).
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, projection-narrowing error,
/// scan/decode error, memory exhaustion, or Arrow batch construction failure.
async fn execute_two_pass_top_k(
    spec: Arc<FusedTwoPassTopKSpec>,
    context: Arc<TaskContext>,
    diag_metrics: Option<TwoPassDiagCounters>,
    substrate: TwoPassSubstrateMetrics,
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

    // Pass 1: strict scalar-column-only parallel `twopass_bare` admission with
    // hash-partitioned parallel owner merge.
    let admission = Arc::new(
        run_pass1_parallel(
            &spec,
            &object_store,
            attempt_cancel.clone(),
            &pool,
            target_partitions,
            diag_metrics.as_ref(),
            &substrate,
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

    // Pass 2: route every engine-eligible two-pass shape through the bounded
    // `oracle/engine/` pipeline (`T1` + `BlockStore` + parallel `OwnerFold`).
    if supports_engine_pass2(&spec) {
        return execute_engine_pass2(EnginePass2Args {
            spec,
            object_store,
            pool,
            admission,
            diag_metrics,
            substrate,
            attempt_cancel,
            target_partitions,
        })
        .await;
    }

    let pass2_cfg = Arc::new(Pass2WorkerConfig {
        rider_kinds: spec.riders.iter().map(|r| r.kind.clone()).collect(),
        spec: Arc::clone(&spec),
        object_store: Arc::clone(&object_store),
        pool: Arc::clone(&pool),
        admission,
        diag: diag_metrics.clone(),
        substrate: substrate.clone(),
    });
    let partition_winners =
        run_pass2_parallel_topk(pass2_cfg, attempt_cancel.clone(), target_partitions).await?;

    if let Some(diag) = &diag_metrics {
        diag.publish_peak_overlap();
    }

    emit_two_pass_output_batch(&spec, partition_winners, &pool, attempt_cancel.as_ref())
}

/// Selects and emits the final `offset..offset + limit` Top-K [`RecordBatch`]
/// from completed Pass-2 `partition_winners`, releasing `partition_winners`
/// before settling `output_reservation` to the final batch size.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, memory exhaustion, or Arrow
/// batch construction failure.
fn emit_two_pass_output_batch(
    spec: &FusedTwoPassTopKSpec,
    partition_winners: Vec<WinningRows>,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    let total_candidates: usize = partition_winners.iter().map(WinningRows::len).sum();
    let offset = spec.admission_spec.offset();
    let limit = spec.admission_spec.limit();
    if offset >= total_candidates || limit == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    let retention = offset.saturating_add(limit).min(total_candidates);
    let mut output_reservation = FusedReservation::new("FusedTwoPassTopK::output", pool);

    let batch = if partition_winners.len() == 1 {
        // Single non-empty partition is already in exact final Top-K order.
        let winners = &partition_winners[0];
        let slice_end = winners.len().min(retention);
        let slice_len = slice_end.saturating_sub(offset);
        output_reservation.sync_exact(slice_len.saturating_mul(size_of::<usize>()))?;
        let slice_indices: Vec<usize> = (offset..slice_end).collect();
        let output_est = winners
            .estimate_emit_bytes(spec, &slice_indices)
            .saturating_add(slice_indices.capacity().saturating_mul(size_of::<usize>()));
        output_reservation.sync_exact(output_est)?;
        emit_winning_rows_batch(spec, winners, &slice_indices)?
    } else {
        let Some(batch) = merge_and_emit_multi_partition_winners(
            spec,
            &partition_winners,
            retention,
            offset,
            &mut output_reservation,
            cancel,
        )?
        else {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        };
        batch
    };

    drop(partition_winners);
    output_reservation.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, Some(output_reservation)))
}

/// Merges `<= P * retention` partition winners through one bounded
/// [`StreamingTopK`] and emits the `offset..` slice, returning `Ok(None)` when
/// `offset` meets or exceeds the merged winner count.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, memory exhaustion, or Arrow
/// batch construction failure.
fn merge_and_emit_multi_partition_winners(
    spec: &FusedTwoPassTopKSpec,
    partition_winners: &[WinningRows],
    retention: usize,
    offset: usize,
    output_reservation: &mut FusedReservation,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<Option<RecordBatch>> {
    let topk_spec = build_two_pass_topk_spec(spec, retention);
    let num_key_cols = spec.group_scan_cols.len();
    let aggs = [AggKind::CountStar];
    let mut topk = StreamingTopK::<(usize, usize)>::try_new(
        &topk_spec,
        num_key_cols,
        &aggs,
        output_reservation,
        0,
    )?;
    let empty_store = StrStore::new(&[], &[]);
    let scalar_pos = spec.scalar_group_pos;
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    let mut seen = 0usize;

    for (part_idx, winners) in partition_winners.iter().enumerate() {
        for row_idx in 0..winners.len() {
            if (seen & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            seen += 1;
            let acc_slots = [AccSlot {
                lo: winners.counts[row_idx],
                hi: 0,
            }];
            let scalar_val = borrowed_col_sort_val(
                &winners.cols[scalar_pos],
                &winners.arena,
                &winners.dicts,
                row_idx,
                &mut inline_buf,
            );
            topk.push_candidate(
                (part_idx, row_idx),
                &acc_slots,
                |_| scalar_val,
                &empty_store,
                output_reservation,
                0,
            )?;
        }
    }

    let (winning_refs, _winning_acc) = topk.finish_cancellable(output_reservation, 0, cancel)?;
    if offset >= winning_refs.len() {
        return Ok(None);
    }
    let slice_refs = &winning_refs[offset..];
    let output_est = estimate_multi_partition_emit_bytes(spec, partition_winners, slice_refs);
    let live_res = output_reservation.reserved();
    output_reservation.sync_exact(live_res.saturating_add(output_est))?;
    emit_multi_partition_winners_batch(spec, partition_winners, slice_refs).map(Some)
}

// ============================================================================
// Pass 1: Parallel scalar-only `twopass_bare` (1-bit duplicate bitset)
// ============================================================================

include!("two_pass_exec/pass1_state.rs");
include!("two_pass_exec/pass1_workers.rs");
include!("two_pass_exec/dispatch_and_groups.rs");
include!("two_pass_exec/winners.rs");
include!("two_pass_exec/pass2_probe.rs");
include!("two_pass_exec/engine_pass2.rs");
include!("two_pass_exec/output.rs");

#[cfg(test)]
pub(crate) mod tests;
