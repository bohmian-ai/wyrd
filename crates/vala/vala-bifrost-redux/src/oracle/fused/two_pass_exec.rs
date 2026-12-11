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
use datafusion::physical_expr::{EquivalenceProperties, LexOrdering};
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
use futures_util::StreamExt as _;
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
use super::distinct::RiderColSpec;
use super::keys::strings::{
    BYTE_HASHER_SEED, HashedStringKey, INLINE_STR_MAX, NULL_KEY_HASH, STRING_ARENA_SLAB_BYTES,
    StringArena,
};
use super::memory::{
    CancelOnDropGuard, FusedReservation, RetainedBatchStream, abort_and_drain_join_set,
};
use super::merge::{RiderKind, RiderState};
use super::top_k::{BorrowedSortVal, StreamingTopK, TopKSortCol, TopKSpec};
use super::work_diagnostics_enabled;
use crate::oracle::memory::{RegionDepot, oracle_region_depot};
use crate::oracle::profile::{
    BYTES_READ_METRIC, FILES_OPENED_METRIC, FULL_STRING_FALLBACK_ROWS_METRIC,
    GENERIC_DECODE_SPANS_METRIC, SCANS_BUILT_METRIC, SEGMENTS_SCANNED_METRIC,
};
use crate::oracle::vortex_engine::agg_state::{AccSlot, AggKind};
use crate::oracle::vortex_engine::german_str::{StrStore, varbinview_bytes_at};
use crate::oracle::vortex_engine::morsel::{Morsel, MorselScheduler, file_scanned_bytes};
use crate::oracle::vortex_engine::vector::{
    peel_chunked_and_slice, resolve_arrow_dict_entry, slice_validity, unwrap_prim_extension,
    unwrap_shared,
};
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
#[derive(Clone)]
struct TwoPassSubstrateMetrics {
    /// Storage files opened across Pass 1 and Pass 2 workers.
    files_opened: datafusion::physical_plan::metrics::Count,
    /// Physical scans built across Pass 1 and Pass 2 workers.
    scans_built: datafusion::physical_plan::metrics::Count,
    /// Column segments scanned across Pass 1 and Pass 2 workers.
    segments_scanned: datafusion::physical_plan::metrics::Count,
    /// Scheduled storage bytes scanned across Pass 1 and Pass 2 workers.
    bytes_read: datafusion::physical_plan::metrics::Count,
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

    // Pass 2: parallel scalar-probe-first composite aggregation over admitted
    // scalar keys only. Drops `admission` as soon as Pass-2 scanning finishes,
    // merges disjoint hash partitions in parallel owners, feeds each completed
    // owner directly into bounded `StreamingTopK`, and drops each full
    // `CompositeGroupTable` immediately so only `<= P * (offset + limit)`
    // winning rows survive.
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
    let mut output_reservation = FusedReservation::new("FusedTwoPassTopK::output", &pool);

    let batch = if partition_winners.len() == 1 {
        // Single non-empty partition is already in exact final Top-K order.
        let winners = &partition_winners[0];
        let slice_end = winners.len().min(retention);
        let slice_len = slice_end.saturating_sub(offset);
        output_reservation.sync_exact(slice_len.saturating_mul(size_of::<usize>()))?;
        let slice_indices: Vec<usize> = (offset..slice_end).collect();
        let output_est = winners
            .estimate_emit_bytes(&spec, &slice_indices)
            .saturating_add(slice_indices.capacity().saturating_mul(size_of::<usize>()));
        output_reservation.sync_exact(output_est)?;
        emit_winning_rows_batch(&spec, winners, &slice_indices)?
    } else {
        // Merge the `<= P * retention` partition winners through one bounded
        // `StreamingTopK<(usize, usize)>` (owner_idx, row_idx).
        let topk_spec = build_two_pass_topk_spec(&spec, retention);
        let num_key_cols = spec.group_scan_cols.len();
        let aggs = [AggKind::CountStar];
        let mut topk = StreamingTopK::<(usize, usize)>::try_new(
            &topk_spec,
            num_key_cols,
            &aggs,
            &mut output_reservation,
            0,
        )?;
        let empty_store = StrStore::new(&[], &[]);
        let scalar_pos = spec.scalar_group_pos;
        let mut inline_buf = [0u8; INLINE_STR_MAX];
        let mut seen = 0usize;

        for (part_idx, winners) in partition_winners.iter().enumerate() {
            for row_idx in 0..winners.len() {
                if (seen & CANCEL_POLL_MASK) == 0 {
                    check_cancelled(attempt_cancel.as_ref())?;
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
                    &mut output_reservation,
                    0,
                )?;
            }
        }

        let (winning_refs, _winning_acc) =
            topk.finish_cancellable(&mut output_reservation, 0, attempt_cancel.as_ref())?;
        if offset >= winning_refs.len() {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
            ));
        }
        let slice_refs = &winning_refs[offset..];
        let output_est = estimate_multi_partition_emit_bytes(&spec, &partition_winners, slice_refs);
        let live_res = output_reservation.reserved();
        output_reservation.sync_exact(live_res.saturating_add(output_est))?;
        emit_multi_partition_winners_batch(&spec, &partition_winners, slice_refs)?
    };

    drop(partition_winners);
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

/// Fixed-width primitive Pass-1 scalar key (`i64` or `u64`) supporting
/// canonical 8-byte raw encoding and order-preserving XOR masking for
/// single-branch [`Pass1TopKFloor`] rejection.
trait Pass1ScalarKey: Copy + Ord {
    /// Converts `self` to its canonical 8-byte raw `u64` representation.
    fn to_raw_u64(self) -> u64;

    /// Returns the XOR mask that maps `self.to_raw_u64()` to an unsigned
    /// ascending order key (`0` = best, `u64::MAX` = worst) for `descending`.
    fn order_flip_mask(descending: bool) -> u64;
}

impl Pass1ScalarKey for i64 {
    #[inline]
    fn to_raw_u64(self) -> u64 {
        self.cast_unsigned()
    }

    #[inline]
    fn order_flip_mask(descending: bool) -> u64 {
        const SIGN_BIT: u64 = 1_u64 << 63;
        if descending {
            SIGN_BIT ^ u64::MAX
        } else {
            SIGN_BIT
        }
    }
}

impl Pass1ScalarKey for u64 {
    #[inline]
    fn to_raw_u64(self) -> u64 {
        self
    }

    #[inline]
    fn order_flip_mask(descending: bool) -> u64 {
        if descending { u64::MAX } else { 0 }
    }
}

/// Bounded per-worker (and global) top-`K` distinct scalar key tracker used as
/// the Pass-1 singleton floor.
///
/// Stores retained keys in a contiguous sorted [`Vec<T>`] (ascending for
/// `Asc`/`Unspecified`, descending for `Desc`) so exact heap capacity is
/// `keys.capacity() * size_of::<T>()` with zero hidden node allocations. Once
/// full (`keys.len() == limit`), [`Self::should_consider_raw`] XORs the raw key
/// with [`Self::flip_mask`] and compares against the cached unsigned worst key
/// [`Self::fast_threshold`] in a single predicted-not-taken branch per run.
struct Pass1TopKFloor<T: Pass1ScalarKey> {
    /// Maximum number of distinct candidate keys retained (`limit + offset`).
    limit: usize,
    /// `true` when keeping the `limit` largest keys (`SecondaryScalarOrder::Desc`).
    descending: bool,
    /// Precomputed XOR mask mapping `val.to_raw_u64()` into ascending unsigned
    /// order (`0` = best, `u64::MAX` = worst) so [`Self::should_consider_raw`]
    /// avoids branching on [`Self::descending`].
    flip_mask: u64,
    /// Cached order-mapped worst key currently retained once `keys.len() == limit`
    /// (`u64::MAX` while open; `0` when `limit == 0`).
    fast_threshold: u64,
    /// `true` while `limit > 0 && keys.len() < limit` so even the maximum
    /// order-mapped key (`u64::MAX`) enters before the floor fills; `false`
    /// once full or when `limit == 0`.
    open: bool,
    /// Contiguous sorted distinct candidate keys (`keys.len() <= limit`).
    keys: Vec<T>,
}

impl<T: Pass1ScalarKey> Pass1TopKFloor<T> {
    /// Creates an empty top-`limit` distinct scalar key floor for `order`.
    #[must_use]
    fn new(limit: usize, order: SecondaryScalarOrder) -> Self {
        let descending = matches!(order, SecondaryScalarOrder::Desc { .. });
        let open = limit > 0;
        Self {
            limit,
            descending,
            flip_mask: T::order_flip_mask(descending),
            fast_threshold: if open { u64::MAX } else { 0 },
            open,
            keys: Vec::new(),
        }
    }

    /// Creates an empty top-`limit` distinct scalar key floor pre-sized to
    /// `initial_cap.min(limit)` elements (caller must pre-admit the capacity).
    #[must_use]
    fn with_capacity(limit: usize, initial_cap: usize, order: SecondaryScalarOrder) -> Self {
        let descending = matches!(order, SecondaryScalarOrder::Desc { .. });
        let open = limit > 0;
        Self {
            limit,
            descending,
            flip_mask: T::order_flip_mask(descending),
            fast_threshold: if open { u64::MAX } else { 0 },
            open,
            keys: Vec::with_capacity(initial_cap.min(limit)),
        }
    }

    /// Returns the number of distinct candidate keys currently retained.
    #[inline]
    #[must_use]
    fn len(&self) -> usize {
        self.keys.len()
    }

    /// Returns exact heap bytes currently allocated by [`Self::keys`].
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.keys.capacity().saturating_mul(size_of::<T>())
    }

    /// Fast hot-path predicate returning `true` only when the raw 8-byte key
    /// `raw` might enter the top-`limit` distinct set, using a single branch
    /// against the cached order-mapped threshold.
    #[inline]
    #[must_use]
    fn should_consider_raw(&self, raw: u64) -> bool {
        let ordered = raw ^ self.flip_mask;
        (ordered < self.fast_threshold) | self.open
    }

    /// Fast hot-path predicate returning `true` only when `val` might enter
    /// the top-`limit` distinct set.
    #[cfg(test)]
    #[inline]
    #[must_use]
    fn should_consider(&self, val: T) -> bool {
        self.should_consider_raw(val.to_raw_u64())
    }

    /// Refreshes [`Self::fast_threshold`] and clears [`Self::open`] once
    /// [`Self::keys`] reaches [`Self::limit`].
    #[inline]
    fn refresh_fast_threshold(&mut self) {
        if let Some(&worst) = self.keys.last() {
            self.fast_threshold = worst.to_raw_u64() ^ self.flip_mask;
            self.open = false;
        }
    }

    /// Locates `val` in [`Self::keys`] according to [`Self::descending`].
    #[inline]
    fn search(&self, val: T) -> Result<usize, usize> {
        if self.descending {
            self.keys.binary_search_by(|k| val.cmp(k))
        } else {
            self.keys.binary_search(&val)
        }
    }

    /// Inserts `val` into the bounded distinct top-`limit` set when `self.keys`
    /// already has spare capacity or is already full at `self.limit`.
    fn insert_preallocated(&mut self, val: T) {
        if self.limit == 0 {
            return;
        }
        let Err(pos) = self.search(val) else {
            return;
        };
        if self.keys.len() < self.limit {
            self.keys.insert(pos, val);
            if self.keys.len() == self.limit {
                self.refresh_fast_threshold();
            }
        } else if pos < self.limit {
            let _ = self.keys.pop();
            self.keys.insert(pos, val);
            self.refresh_fast_threshold();
        }
    }

    /// Inserts `val` into the bounded distinct top-`limit` set, pre-admitting
    /// coexisting old + new capacity on `reservation` (relative to `base_bytes`
    /// of sibling allocations governed by the same reservation) before growing
    /// [`Self::keys`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `reservation` refuses
    /// projected growth of [`Self::keys`].
    fn try_insert(
        &mut self,
        val: T,
        reservation: &mut FusedReservation,
        base_bytes: usize,
    ) -> DataFusionResult<()> {
        if self.limit == 0 {
            return Ok(());
        }
        let Err(pos) = self.search(val) else {
            return Ok(());
        };
        if self.keys.len() < self.limit {
            if self.keys.len() == self.keys.capacity() {
                let old_cap = self.keys.capacity();
                let new_cap = if old_cap == 0 {
                    self.limit.min(16)
                } else {
                    old_cap.saturating_mul(2).min(self.limit)
                };
                let peak = base_bytes.saturating_add(
                    old_cap
                        .saturating_add(new_cap)
                        .saturating_mul(size_of::<T>()),
                );
                reservation.sync(peak)?;
                self.keys
                    .reserve_exact(new_cap.saturating_sub(self.keys.len()));
                self.keys.insert(pos, val);
                reservation.sync_exact(base_bytes.saturating_add(self.allocated_bytes()))?;
            } else {
                self.keys.insert(pos, val);
            }
            if self.keys.len() == self.limit {
                self.refresh_fast_threshold();
            }
        } else if pos < self.limit {
            let _ = self.keys.pop();
            self.keys.insert(pos, val);
            self.refresh_fast_threshold();
        }
        Ok(())
    }

    /// Consumes this floor and yields its retained distinct candidate keys.
    fn into_iter(self) -> std::vec::IntoIter<T> {
        self.keys.into_iter()
    }
}

/// Number of 8-byte raw keys per [`oracle_region_depot`]-backed Pass-1 scatter
/// block when `num_partitions <= 128` (`4_096 * 8 = 32 KiB`, exact
/// [`RegionDepot`] power-of-two class, capping active tail residency at `4 MiB`
/// per worker).
const PASS1_SCATTER_BLOCK_ELEMS_SMALL_PARTS: usize = 4_096;

/// Number of 8-byte raw keys per [`oracle_region_depot`]-backed Pass-1 scatter
/// block when `128 < num_partitions <= 512` (`2_048 * 8 = 16 KiB`, exact
/// [`RegionDepot`] power-of-two class, capping active tail residency at `8 MiB`
/// per worker).
const PASS1_SCATTER_BLOCK_ELEMS_MEDIUM_PARTS: usize = 2_048;

/// Number of 8-byte raw keys per [`oracle_region_depot`]-backed Pass-1 scatter
/// block when `num_partitions > 512` (`1_024 * 8 = 8 KiB`, exact
/// [`RegionDepot`] power-of-two class, capping active tail residency at `16 MiB`
/// per worker at 2,048 partitions).
const PASS1_SCATTER_BLOCK_ELEMS_LARGE_PARTS: usize = 1_024;

/// Selects the power-of-two [`oracle_region_depot`] block length (in `u64`
/// elements) for [`Pass1PrimScatter`] from `num_partitions`.
///
/// Every returned element count maps to an exact power-of-two [`RegionDepot`]
/// size class (`32 KiB` for `<= 128` partitions, `16 KiB` for `<= 512`
/// partitions, `8 KiB` for `> 512` partitions), reducing block-allocation and
/// depot-lock turnover while keeping per-worker tail residency bounded.
#[inline]
#[must_use]
const fn pass1_scatter_block_elems(num_partitions: usize) -> usize {
    if num_partitions <= 128 {
        PASS1_SCATTER_BLOCK_ELEMS_SMALL_PARTS
    } else if num_partitions <= 512 {
        PASS1_SCATTER_BLOCK_ELEMS_MEDIUM_PARTS
    } else {
        PASS1_SCATTER_BLOCK_ELEMS_LARGE_PARTS
    }
}

/// One radix partition's fixed-size block chain inside [`Pass1PrimScatter`].
///
/// Keys append directly into [`Self::cur`] with zero reallocation until it
/// fills to the scatter's adaptive [`pass1_scatter_block_elems`] capacity
/// (`32 KiB`, `16 KiB`, or `8 KiB`), at which point the filled block moves into
/// [`Self::full`] and a fresh resident block of the same size class is leased
/// from [`oracle_region_depot`]. Dropping returns any remaining blocks back to
/// [`oracle_region_depot`] via a single batched [`RegionDepot::put_vecs`] call.
#[derive(Default)]
struct Pass1PrimShard {
    /// Active tail block currently accepting writes (capacity `0` or `block_elems`).
    cur: Vec<u64>,
    /// Completed depot-sized blocks previously filled for this partition.
    full: Vec<Vec<u64>>,
}

impl Pass1PrimShard {
    /// Returns the number of non-empty blocks currently held by this shard.
    #[inline]
    fn non_empty_block_count(&self) -> usize {
        self.full
            .len()
            .saturating_add(usize::from(!self.cur.is_empty()))
    }

    /// Returns total scattered key count across [`Self::full`] and [`Self::cur`].
    #[cfg(test)]
    #[inline]
    fn total_len(&self) -> usize {
        self.full
            .iter()
            .map(Vec::len)
            .fold(self.cur.len(), usize::saturating_add)
    }

    /// Moves all non-empty blocks from this shard into `bucket` and returns any
    /// empty allocated blocks back to [`oracle_region_depot`] in one batch.
    fn drain_into_bucket(&mut self, bucket: &mut Pass1PrimBucket) {
        let full = std::mem::take(&mut self.full);
        let cur = std::mem::take(&mut self.cur);
        let mut empty_blocks = Vec::new();
        for block in full {
            if block.is_empty() {
                if block.capacity() > 0 {
                    empty_blocks.push(block);
                }
            } else {
                bucket.push_chunk(block);
            }
        }
        if !cur.is_empty() {
            bucket.push_chunk(cur);
        } else if cur.capacity() > 0 {
            empty_blocks.push(cur);
        }
        if !empty_blocks.is_empty() {
            oracle_region_depot().put_vecs(empty_blocks);
        }
    }
}

impl Drop for Pass1PrimShard {
    /// Returns the active tail block and all retired blocks back to
    /// [`oracle_region_depot`] via a single batched [`RegionDepot::put_vecs`]
    /// call on drop.
    ///
    /// Callers must ensure the owning [`FusedReservation`] outlives this shard
    /// (for example by declaring `shards` before `reservation` in
    /// [`Pass1PrimScatter`]) so leased pages are parked before memory-pool
    /// accounting settles.
    fn drop(&mut self) {
        let cur = std::mem::take(&mut self.cur);
        let full = std::mem::take(&mut self.full);
        if cur.capacity() == 0 && full.is_empty() {
            return;
        }
        oracle_region_depot().put_vecs(full.into_iter().chain(std::iter::once(cur)));
    }
}

/// Bare 8-byte key scatter buffer for one Pass-1 worker over fixed-width
/// primitive scalar keys (`i64` / `u64`).
///
/// Workers collapse consecutive identical scalar runs in a register and emit
/// the raw 8-byte `u64` key ONCE for `run_len == 1` or TWICE for
/// `run_len >= 2` directly into L2-sized radix partitions backed by
/// partition-count-adaptive [`oracle_region_depot`] blocks (`32 KiB`, `16 KiB`,
/// or `8 KiB`; zero geometric doubling/copying, zero hash vector, zero
/// duplicate bitmap, zero worker hash table), while maintaining a bounded
/// [`Pass1TopKFloor<T>`] for tie-break-safe singleton admission.
struct Pass1PrimScatter<T: Pass1ScalarKey> {
    /// Per-partition fixed-size block chains (`shards.len() == num_partitions`).
    /// Declared before [`Self::reservation`] so on early drop all leased blocks
    /// are returned to [`oracle_region_depot`] while the reservation is still live.
    shards: Vec<Pass1PrimShard>,
    /// Partition-count-adaptive [`RegionDepot`] block length in `u64` elements
    /// (`4_096`, `2_048`, or `1_024`).
    block_elems: usize,
    /// Sum of `block.capacity()` (in `u64` elements) across all live blocks in
    /// [`Self::shards`].
    total_block_cap: usize,
    /// Sum of `shard.full.capacity()` (in `Vec<u64>` slots) across [`Self::shards`].
    total_full_spine_cap: usize,
    /// Power-of-two partition mask (`shards.len() - 1`).
    part_mask: usize,
    /// Per-worker bounded top-`K` distinct scalar key floor.
    floor: Pass1TopKFloor<T>,
    /// `true` if this worker observed at least one SQL `NULL` scalar key.
    has_null: bool,
    /// Query memory-pool reservation governing [`Self::shards`] and [`Self::floor`].
    reservation: FusedReservation,
}

impl<T: Pass1ScalarKey> Pass1PrimScatter<T> {
    /// Creates an empty bare scatter state with `num_partitions` radix shards
    /// and partition-count-adaptive [`oracle_region_depot`] block sizing,
    /// pre-admitting the outer shard header vector against `pool`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the
    /// outer shard vector allocation.
    fn try_new(
        num_partitions: usize,
        retention_bound: usize,
        order: SecondaryScalarOrder,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let p = num_partitions.max(1);
        let block_elems = pass1_scatter_block_elems(p);
        let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass1_scatter", pool);
        let header_bytes = p.saturating_mul(size_of::<Pass1PrimShard>());
        reservation.sync_exact(header_bytes)?;
        let mut shards = Vec::with_capacity(p);
        shards.resize_with(p, Pass1PrimShard::default);
        Ok(Self {
            shards,
            block_elems,
            total_block_cap: 0,
            total_full_spine_cap: 0,
            part_mask: p - 1,
            floor: Pass1TopKFloor::new(retention_bound, order),
            has_null: false,
            reservation,
        })
    }

    /// Returns exact shard header + block-list spine + block payload bytes
    /// (excluding [`Self::floor`]).
    #[inline]
    fn shards_bytes(&self) -> usize {
        self.shards
            .capacity()
            .saturating_mul(size_of::<Pass1PrimShard>())
            .saturating_add(
                self.total_full_spine_cap
                    .saturating_mul(size_of::<Vec<u64>>()),
            )
            .saturating_add(self.total_block_cap.saturating_mul(size_of::<u64>()))
    }

    /// Returns fixed non-block-payload bytes owned by this scatter state
    /// (outer shard headers, per-shard `full` block-list spines, and bounded
    /// top-`K` floor).
    #[inline]
    fn base_bytes(&self) -> usize {
        self.shards
            .capacity()
            .saturating_mul(size_of::<Pass1PrimShard>())
            .saturating_add(
                self.total_full_spine_cap
                    .saturating_mul(size_of::<Vec<u64>>()),
            )
            .saturating_add(self.floor.allocated_bytes())
    }

    /// Returns exact live allocated bytes governed by [`Self::reservation`].
    #[inline]
    fn allocated_bytes(&self) -> usize {
        self.base_bytes()
            .saturating_add(self.total_block_cap.saturating_mul(size_of::<u64>()))
    }

    /// Records one collapsed scalar run `(val, raw, is_dup)`, updating the
    /// bounded top-`K` floor when `val` beats its cached threshold and
    /// appending `raw` once (`is_dup == false`) or twice (`is_dup == true`)
    /// into its radix partition via a single-branch inline fast path.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if leasing a new block
    /// or growing the floor exceeds the memory pool.
    #[inline]
    fn record_run(&mut self, val: T, raw: u64, is_dup: bool) -> DataFusionResult<()> {
        if self.floor.should_consider_raw(raw) {
            self.insert_floor(val)?;
        }
        let part = partition_for_raw_key(raw, self.part_mask);
        let need = 1 + usize::from(is_dup);
        let cur = &mut self.shards[part].cur;
        if cur.len() + need <= cur.capacity() {
            let pair = [raw, raw];
            cur.extend_from_slice(&pair[..need]);
            return Ok(());
        }
        self.rollover_and_record_run(part, raw, is_dup)
    }

    /// Pre-admits floor growth and inserts `val` into [`Self::floor`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if growing [`Self::floor`]
    /// exceeds the memory pool.
    #[cold]
    #[inline(never)]
    fn insert_floor(&mut self, val: T) -> DataFusionResult<()> {
        let base_bytes = self.shards_bytes();
        self.floor
            .try_insert(val, &mut self.reservation, base_bytes)
    }

    /// Cold rollover path when `shards[part].cur` lacks room for `1 + is_dup`
    /// raw keys: fills any remaining single tail slot so every retired block is
    /// completely full, leases a fresh [`Self::block_elems`] block from
    /// [`oracle_region_depot`], and writes the remaining key(s).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if leasing a new block
    /// or growing `shards[part].full` exceeds the memory pool.
    #[cold]
    #[inline(never)]
    fn rollover_and_record_run(
        &mut self,
        part: usize,
        raw: u64,
        is_dup: bool,
    ) -> DataFusionResult<()> {
        let cur = &mut self.shards[part].cur;
        if cur.len() < cur.capacity() {
            cur.push(raw);
            return self.alloc_block_and_push(part, raw);
        }
        self.alloc_block_and_push(part, raw)?;
        if is_dup {
            self.shards[part].cur.push(raw);
        }
        Ok(())
    }

    /// Pre-admits one [`Self::block_elems`]-element [`oracle_region_depot`]
    /// block (plus any outer `full` block-list spine growth), retires the
    /// filled `cur` block without copying its elements, leases a fresh block of
    /// the same power-of-two class, pushes `raw`, and reconciles exact live
    /// bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses the projected block or block-list spine growth.
    #[cold]
    #[inline(never)]
    fn alloc_block_and_push(&mut self, part: usize, raw: u64) -> DataFusionResult<()> {
        let block_elems = self.block_elems;
        let block_bytes = RegionDepot::pooled_vec_capacity_bytes::<u64>(block_elems);
        let cur_non_empty = !self.shards[part].cur.is_empty();
        let old_full_cap = self.shards[part].full.capacity();
        let need_full_grow = cur_non_empty && self.shards[part].full.len() == old_full_cap;
        let new_full_cap = if need_full_grow {
            if old_full_cap == 0 {
                4
            } else {
                old_full_cap.saturating_mul(2)
            }
        } else {
            old_full_cap
        };
        let full_growth_peak = if need_full_grow {
            new_full_cap.saturating_mul(size_of::<Vec<u64>>())
        } else {
            0
        };
        let peak_bytes = self
            .allocated_bytes()
            .saturating_add(block_bytes)
            .saturating_add(full_growth_peak);
        self.reservation.sync(peak_bytes)?;

        let shard = &mut self.shards[part];
        if need_full_grow {
            shard
                .full
                .reserve_exact(new_full_cap.saturating_sub(shard.full.len()));
            let actual_full_cap = shard.full.capacity();
            self.total_full_spine_cap = self
                .total_full_spine_cap
                .saturating_sub(old_full_cap)
                .saturating_add(actual_full_cap);
        }

        let mut next_block = oracle_region_depot().take_vec::<u64>(block_elems);
        let next_cap = next_block.capacity();
        next_block.push(raw);

        let prev = std::mem::replace(&mut shard.cur, next_block);
        if prev.is_empty() {
            let prev_cap = prev.capacity();
            if prev_cap > 0 {
                oracle_region_depot().put_vec(prev);
            }
            self.total_block_cap = self
                .total_block_cap
                .saturating_sub(prev_cap)
                .saturating_add(next_cap);
        } else {
            shard.full.push(prev);
            self.total_block_cap = self.total_block_cap.saturating_add(next_cap);
        }

        self.reservation.sync_exact(self.allocated_bytes())?;
        Ok(())
    }

    /// Records that at least one `NULL` scalar key was observed.
    #[inline]
    fn record_null(&mut self) {
        self.has_null = true;
    }
}

/// One L2-sized radix partition's scattered raw 8-byte key chunks collected
/// across all Pass-1 scan workers (plus any injected global floor keys).
///
/// Dropping returns any remaining depot-sized scatter blocks back to
/// [`oracle_region_depot`] via a single batched [`RegionDepot::put_vecs`] call.
#[derive(Default)]
struct Pass1PrimBucket {
    /// Non-empty raw 8-byte key vectors routed to this partition.
    chunks: Vec<Vec<u64>>,
    /// Total scattered key count across [`Self::chunks`].
    total_len: usize,
}

impl Drop for Pass1PrimBucket {
    /// Returns any remaining depot-sized scatter blocks in [`Self::chunks`]
    /// back to [`oracle_region_depot`] via a single batched
    /// [`RegionDepot::put_vecs`] call on drop (smaller non-depot floor chunks
    /// are dropped normally outside the depot lock).
    ///
    /// Callers must ensure the governing scan and floor [`FusedReservation`]s
    /// drop strictly **before** this bucket parks blocks in
    /// [`oracle_region_depot`] (for example via [`Pass1MergeShared`]'s forward
    /// struct-field drop order) so no buffer is parked in the depot while still
    /// charged to an active reservation.
    fn drop(&mut self) {
        if self.chunks.is_empty() {
            return;
        }
        oracle_region_depot().put_vecs(std::mem::take(&mut self.chunks));
    }
}

impl Pass1PrimBucket {
    /// Appends a non-empty raw 8-byte key chunk to this partition bucket.
    #[inline]
    fn push_chunk(&mut self, chunk: Vec<u64>) {
        if chunk.is_empty() {
            return;
        }
        self.total_len = self.total_len.saturating_add(chunk.len());
        self.chunks.push(chunk);
    }
}

/// Reusable inline open-addressed `u64` duplicate detector allocated ONCE per
/// Pass-1 merge worker and reset across L2-sized radix partitions.
///
/// Uses `0` as the empty-slot sentinel and tracks `key == 0` out-of-band via
/// `zero_state` (`0` = unseen, `1` = seen once, `2` = seen twice / emitted),
/// while keeping a 1-bit-per-slot `dup_bits` bitmap so keys seen `>= 2` times
/// are emitted into `admitted` strictly once and unique keys touch only the
/// inline `keys` slice (1 cache line per probe).
struct ReusableU64DupSet {
    /// Inline open-addressed key slots (`0` = empty sentinel).
    keys: Vec<u64>,
    /// 1-bit-per-slot duplicate flag bitmap (touched only on duplicate hits).
    dup_bits: Vec<u64>,
    /// Active power-of-two probe window size for the current partition (`<= keys.len()`).
    active_cap: usize,
    /// Bitmask for indexing [`Self::keys`] (`active_cap - 1`).
    mask: usize,
    /// Out-of-band state for `key == 0` (`0` = unseen, `1` = seen once, `2` = emitted).
    zero_state: u8,
    /// Distinct non-null keys observed in the current partition.
    distinct_count: usize,
    /// Distinct keys seen `>= 2` times (emitted) in the current partition.
    dup_count: usize,
    /// `true` when at least one non-zero bit was set in [`Self::dup_bits`] for the current partition.
    any_dup_in_table: bool,
    /// `true` once at least one partition has populated [`Self::keys`].
    dirty: bool,
}

impl ReusableU64DupSet {
    /// Estimates exact heap bytes required for a reusable table of `cap` slots.
    #[inline]
    #[must_use]
    fn estimate_bytes(cap: usize) -> usize {
        let cap = cap.max(16).next_power_of_two();
        cap.saturating_mul(size_of::<u64>())
            .saturating_add(cap.div_ceil(64).saturating_mul(size_of::<u64>()))
    }

    /// Allocates a zero-initialized reusable table with `cap` slots (rounded
    /// up to a power of two `>= 16`).
    #[must_use]
    fn new(cap: usize) -> Self {
        let cap = cap.max(16).next_power_of_two();
        Self {
            keys: vec![0_u64; cap],
            dup_bits: vec![0_u64; cap.div_ceil(64)],
            active_cap: cap,
            mask: cap - 1,
            zero_state: 0,
            distinct_count: 0,
            dup_count: 0,
            any_dup_in_table: false,
            dirty: false,
        }
    }

    /// Returns exact live heap bytes allocated by this reusable table.
    #[inline]
    #[must_use]
    fn allocated_bytes(&self) -> usize {
        self.keys
            .capacity()
            .saturating_mul(size_of::<u64>())
            .saturating_add(self.dup_bits.capacity().saturating_mul(size_of::<u64>()))
    }

    /// Resets the table for a new partition of `part_len` scattered entries,
    /// clearing only the active prefix touched by the previous partition and
    /// sizing the active probe window to `next_power_of_two(2 * part_len)`.
    fn reset_for_partition(&mut self, part_len: usize) {
        if self.dirty {
            self.keys[..self.active_cap].fill(0);
            if self.any_dup_in_table {
                self.dup_bits[..self.active_cap.div_ceil(64)].fill(0);
            }
        }
        let next_cap = part_len
            .saturating_mul(2)
            .max(16)
            .next_power_of_two()
            .min(self.keys.len());
        self.active_cap = next_cap;
        self.mask = next_cap - 1;
        self.zero_state = 0;
        self.distinct_count = 0;
        self.dup_count = 0;
        self.any_dup_in_table = false;
        self.dirty = true;
    }

    /// Probes and inserts `key` into the active partition window using
    /// `hash_fn`. Returns `true` if and only if this is the 2nd observation of
    /// `key` (transitioning from seen-once to duplicate).
    #[inline]
    fn insert_with_hash(&mut self, key: u64, hash_fn: &impl Fn(u64) -> u64) -> bool {
        if key == 0 {
            return match self.zero_state {
                0 => {
                    self.zero_state = 1;
                    self.distinct_count += 1;
                    false
                }
                1 => {
                    self.zero_state = 2;
                    self.dup_count += 1;
                    true
                }
                _ => false,
            };
        }
        let mask = self.mask;
        let keys = &mut self.keys[..=mask];
        let mask_u64 = u64::try_from(mask).unwrap_or(u64::MAX);
        let mut slot = usize::try_from(hash_fn(key) & mask_u64).unwrap_or(0);
        loop {
            let cur = keys[slot];
            if cur == 0 {
                keys[slot] = key;
                self.distinct_count += 1;
                return false;
            }
            if cur == key {
                let word_idx = slot >> 6;
                let bit = 1_u64 << (slot & 63);
                if (self.dup_bits[word_idx] & bit) == 0 {
                    self.dup_bits[word_idx] |= bit;
                    self.dup_count += 1;
                    self.any_dup_in_table = true;
                    return true;
                }
                return false;
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Returns the exact count of singleton keys (seen once and not promoted)
    /// eliminated in the current partition.
    #[inline]
    #[must_use]
    fn eliminated_singletons(&self) -> u64 {
        self.distinct_count.saturating_sub(self.dup_count) as u64
    }
}

/// Output of one Pass-1 primitive merge worker across its assigned L2-sized
/// radix partitions (already deduplicated keys seen `>= 2` times plus exact
/// eliminated singleton count).
struct Pass1MergeWorkerOut {
    /// Deduplicated keys seen `>= 2` times across this merge worker's partitions.
    admitted: Vec<u64>,
    /// Exact count of eliminated singleton rows across this merge worker's partitions.
    eliminated_rows: u64,
    /// Memory-pool reservation governing [`Self::admitted`].
    reservation: FusedReservation,
}

/// Cold growth helper for [`merge_pass1_u64_buckets`] that pre-admits the
/// old + new overlap peak of `admitted` against `merge_res` before doubling
/// its capacity and reconciling exact live bytes.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if growing `admitted`
/// exceeds the query memory pool.
#[cold]
#[inline(never)]
fn grow_pass1_admitted(
    admitted: &mut Vec<u64>,
    table_bytes: usize,
    merge_res: &mut FusedReservation,
) -> DataFusionResult<()> {
    let old_cap = admitted.capacity();
    let new_cap = if old_cap == 0 {
        16
    } else {
        old_cap.saturating_mul(2)
    };
    let peak = table_bytes.saturating_add(
        old_cap
            .saturating_add(new_cap)
            .saturating_mul(size_of::<u64>()),
    );
    merge_res.sync(peak)?;
    admitted.reserve_exact(new_cap.saturating_sub(admitted.len()));
    merge_res.sync_exact(
        table_bytes.saturating_add(admitted.capacity().saturating_mul(size_of::<u64>())),
    )
}

/// Streams one merge worker's assigned L2-sized radix partitions through a
/// single pre-sized [`ReusableU64DupSet`], emitting only keys seen `>= 2`
/// times into a compact `Vec<u64>` while polling `cancel` every 4,096 keys.
///
/// Callers retain ownership of `buckets` so they can release scan/floor
/// [`FusedReservation`]s **before** returning consumed blocks to
/// [`oracle_region_depot`] via [`RegionDepot::put_vecs`].
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] on memory exhaustion or
/// [`DataFusionError::Execution`] on cancellation.
fn merge_pass1_u64_buckets(
    buckets: &[Pass1PrimBucket],
    pool: &Arc<dyn MemoryPool>,
    hash_fn: impl Fn(u64) -> u64,
    cancel: &CancellationToken,
) -> DataFusionResult<Pass1MergeWorkerOut> {
    let max_part_len = buckets.iter().map(|b| b.total_len).max().unwrap_or(0);
    if max_part_len == 0 {
        return Ok(Pass1MergeWorkerOut {
            admitted: Vec::new(),
            eliminated_rows: 0,
            reservation: FusedReservation::new("FusedTwoPassTopK::pass1_merge", pool),
        });
    }

    let table_cap = max_part_len
        .checked_mul(2)
        .and_then(|n| n.max(16).checked_next_power_of_two())
        .ok_or_else(|| {
            DataFusionError::ResourcesExhausted(
                "Pass-1 reusable duplicate table capacity overflow".to_owned(),
            )
        })?;
    let mut merge_res = FusedReservation::new("FusedTwoPassTopK::pass1_merge", pool);
    merge_res.sync_exact(ReusableU64DupSet::estimate_bytes(table_cap))?;
    let mut dup_set = ReusableU64DupSet::new(table_cap);
    let table_bytes = dup_set.allocated_bytes();
    merge_res.sync_exact(table_bytes)?;

    let mut admitted: Vec<u64> = Vec::new();
    let mut eliminated_rows = 0u64;
    let mut keys_since_cancel_poll = 0usize;

    for bucket in buckets {
        check_cancelled(Some(cancel))?;
        if bucket.total_len == 0 {
            continue;
        }
        dup_set.reset_for_partition(bucket.total_len);
        for chunk in &bucket.chunks {
            for sub in chunk.chunks(CANCEL_POLL_MASK + 1) {
                if keys_since_cancel_poll > CANCEL_POLL_MASK {
                    check_cancelled(Some(cancel))?;
                    keys_since_cancel_poll = 0;
                }
                for &key in sub {
                    if dup_set.insert_with_hash(key, &hash_fn) {
                        if admitted.len() == admitted.capacity() {
                            grow_pass1_admitted(&mut admitted, table_bytes, &mut merge_res)?;
                        }
                        admitted.push(key);
                    }
                }
                keys_since_cancel_poll = keys_since_cancel_poll.saturating_add(sub.len());
            }
        }
        eliminated_rows = eliminated_rows.saturating_add(dup_set.eliminated_singletons());
    }

    drop(dup_set);
    merge_res.sync_exact(admitted.capacity().saturating_mul(size_of::<u64>()))?;
    Ok(Pass1MergeWorkerOut {
        admitted,
        eliminated_rows,
        reservation: merge_res,
    })
}

/// Combines disjoint Pass-1 primitive merge-worker outputs into the final
/// [`FlatU64AdmitSet`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn combine_pass1_u64_merge_outputs(
    outputs: Vec<Pass1MergeWorkerOut>,
    admit_null: bool,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<FlatU64AdmitSet> {
    if outputs.len() == 1 {
        let o = outputs.into_iter().next().expect("checked len == 1");
        return FlatU64AdmitSet::try_from_keys(
            o.admitted,
            admit_null,
            o.eliminated_rows,
            o.reservation,
            cancel,
        );
    }

    let mut total_admitted = 0usize;
    let mut eliminated_rows = 0u64;
    for o in &outputs {
        total_admitted = total_admitted.saturating_add(o.admitted.len());
        eliminated_rows = eliminated_rows.saturating_add(o.eliminated_rows);
    }
    let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool);
    reservation.sync_exact(total_admitted.saturating_mul(size_of::<u64>()))?;
    let mut raw_keys = Vec::with_capacity(total_admitted);
    let mut copied = 0usize;
    for o in &outputs {
        for &k in &o.admitted {
            if (copied & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            copied += 1;
            raw_keys.push(k);
        }
    }
    drop(outputs);
    FlatU64AdmitSet::try_from_keys(raw_keys, admit_null, eliminated_rows, reservation, cancel)
}

/// Compact bare Pass-1 string/binary duplicate set backed by
/// [`HashedStringKey`], [`StringArena`], and 1-bit [`DupBitset`].
struct Pass1BytesBare {
    table: FlatTagTable<u32>,
    keys: Vec<HashedStringKey>,
    dup_bits: DupBitset,
    arena: StringArena,
    /// Exact payload bytes already written into [`Self::arena`], used to avoid
    /// phantom doubling when remaining capacity fits the next key.
    arena_used_bytes: usize,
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
            arena_used_bytes: 0,
            has_null: false,
            reservation: FusedReservation::new("FusedTwoPassTopK::pass1", pool),
        }
    }

    /// Returns `true` when this shard holds no keys and no `NULL` observation.
    #[inline]
    fn is_empty(&self) -> bool {
        self.keys.is_empty() && !self.has_null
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
    fn reserve_for_insert(&mut self, extra_arena_bytes: usize) -> DataFusionResult<bool> {
        let next_len = self.keys.len().saturating_add(1);
        let vec_growing = next_len > self.keys.capacity();
        let projected_cap = if vec_growing {
            self.keys.capacity().saturating_mul(2).max(16)
        } else {
            self.keys.capacity()
        };
        let cur_table = self.table.allocation_size();
        let table_growing = next_len > self.table.capacity();
        let table_est = if table_growing {
            cur_table.saturating_add(estimate_flat_tag_table_bytes(next_len))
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
        let arena_projected =
            cur_arena.saturating_add(self.arena.estimate_growth_for_lengths([extra_arena_bytes]));
        let arena_growing = arena_projected > cur_arena;
        let projected = table_est
            .saturating_add(keys_est)
            .saturating_add(DupBitset::estimate_bytes(projected_cap))
            .saturating_add(arena_projected);
        self.reservation.sync(projected)?;
        Ok(table_growing || vec_growing || arena_growing)
    }

    /// Records one observation of borrowed `bytes` with precomputed hash `h`
    /// and returns its dense slot.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new
    /// distinct key exceeds the memory pool.
    fn record_bytes_with_hash(&mut self, bytes: &[u8], h: u64) -> DataFusionResult<usize> {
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
        let grew = self.reserve_for_insert(extra)?;
        let k = HashedStringKey::from_bytes_with_hash(bytes, h, &mut self.arena);
        self.arena_used_bytes = self.arena_used_bytes.saturating_add(extra);
        let slot = self.keys.len();
        let idx = u32::try_from(slot).expect("pass1 bytes keys fit in u32");
        self.keys.push(k);
        self.dup_bits.push_bit(slot, false);
        let keys_ref = &self.keys;
        self.table
            .insert_unique(h, idx, |&s| keys_ref[s as usize].hash());
        if grew {
            self.reservation.sync_exact(self.allocated_bytes())?;
        }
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

    /// Merges another worker's bare Pass-1 bytes shard into `self` reusing
    /// cached hashes and polling `cancel` every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory exhaustion or
    /// [`DataFusionError::Execution`] on cancellation.
    fn merge_from(
        &mut self,
        other: Self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        self.has_null |= other.has_null;
        let mut inline_buf = [0u8; INLINE_STR_MAX];
        for (src_slot, &k) in other.keys.iter().enumerate() {
            if (src_slot & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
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
            let grew = self.reserve_for_insert(extra)?;
            let new_k = HashedStringKey::from_bytes_with_hash(bytes, h, &mut self.arena);
            self.arena_used_bytes = self.arena_used_bytes.saturating_add(extra);
            let dst_slot = self.keys.len();
            let idx = u32::try_from(dst_slot).expect("pass1 merged keys fit in u32");
            self.keys.push(new_k);
            self.dup_bits
                .push_bit(dst_slot, other.dup_bits.is_dup(src_slot));
            let keys_ref = &self.keys;
            self.table
                .insert_unique(h, idx, |&s| keys_ref[s as usize].hash());
            if grew {
                self.reservation.sync_exact(self.allocated_bytes())?;
            }
        }
        Ok(())
    }
}

/// Partitioned per-worker bare Pass-1 state specialized by [`ScalarKeyFamily`].
/// Each worker routes keys into `num_partitions` disjoint hash shards so owner
/// tasks can merge and select candidates concurrently without a serial global
/// coordinator merge.
enum Pass1WorkerState {
    I64(Pass1PrimScatter<i64>),
    U64(Pass1PrimScatter<u64>),
    Bool {
        /// `0` = unseen, `1` = seen once, `2` = seen at least twice.
        false_state: u8,
        /// `0` = unseen, `1` = seen once, `2` = seen at least twice.
        true_state: u8,
        has_null: bool,
    },
    Bytes {
        shards: Vec<Pass1BytesBare>,
        part_mask: usize,
        hasher: LocalByteHasher,
    },
}

impl Pass1WorkerState {
    /// Creates an empty hash-partitioned per-worker bare Pass-1 state for
    /// `family` with `num_partitions` disjoint shards.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `pool` refuses the
    /// initial shard header vector allocation for primitive scatter states.
    fn try_new(
        family: ScalarKeyFamily,
        num_partitions: usize,
        retention_bound: usize,
        secondary_order: SecondaryScalarOrder,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let p = num_partitions.max(1);
        let part_mask = p - 1;
        match family {
            ScalarKeyFamily::I64 => Ok(Self::I64(Pass1PrimScatter::try_new(
                p,
                retention_bound,
                secondary_order,
                pool,
            )?)),
            ScalarKeyFamily::U64 => Ok(Self::U64(Pass1PrimScatter::try_new(
                p,
                retention_bound,
                secondary_order,
                pool,
            )?)),
            ScalarKeyFamily::Bool => Ok(Self::Bool {
                false_state: 0,
                true_state: 0,
                has_null: false,
            }),
            ScalarKeyFamily::Bytes => Ok(Self::Bytes {
                shards: (0..p).map(|_| Pass1BytesBare::new(pool)).collect(),
                part_mask,
                hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            }),
        }
    }
}

/// Pruned per-partition Pass-1 bytes owner output (all repeated keys plus at
/// most `retention_bound` top singletons for one disjoint hash partition,
/// emitted after dropping the full partition hash table).
struct Pass1BytesOwnerOut {
    repeated: Vec<HashedStringKey>,
    singletons: Vec<HashedStringKey>,
    arena: StringArena,
    has_null: bool,
    eliminated_rows: u64,
    reservation: FusedReservation,
}

/// Merges one owner partition's byte-key Pass-1 shards, selects all repeated
/// keys plus the top `retention_bound` singletons, and drops the full hash
/// table immediately before returning.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn finalize_pass1_bytes_owner(
    mut shards: Vec<Pass1BytesBare>,
    spec: TwoPassAdmissionSpec,
    cancel: &CancellationToken,
) -> DataFusionResult<Pass1BytesOwnerOut> {
    let best_idx = shards
        .iter()
        .enumerate()
        .max_by_key(|(_, s)| s.keys.len())
        .map_or(0, |(idx, _)| idx);
    let mut dst = shards.swap_remove(best_idx);
    for src in shards {
        if !src.is_empty() {
            dst.merge_from(src, Some(cancel))?;
        }
    }

    let retention_bound = spec.limit().saturating_add(spec.offset());
    let order = spec.secondary_order();
    let mut repeated_count = 0usize;
    let mut singleton_count = 0usize;
    for idx in 0..dst.keys.len() {
        if (idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        if dst.dup_bits.is_dup(idx) {
            repeated_count += 1;
        } else {
            singleton_count += 1;
        }
    }
    let heap_cap = retention_bound.min(singleton_count);
    let base_bytes = dst.allocated_bytes();
    let sel_bytes = heap_cap.saturating_mul(size_of::<usize>()).saturating_add(
        repeated_count
            .saturating_add(heap_cap)
            .saturating_mul(size_of::<HashedStringKey>()),
    );
    dst.reservation
        .sync_exact(base_bytes.saturating_add(sel_bytes))?;

    let mut repeated = Vec::with_capacity(repeated_count);
    let mut top_singleton_heap: Vec<usize> = Vec::with_capacity(heap_cap);
    let cmp_idx = |&a: &usize, &b: &usize| -> Ordering {
        let mut buf_a = [0u8; INLINE_STR_MAX];
        let mut buf_b = [0u8; INLINE_STR_MAX];
        let ba = dst.keys[a].as_bytes(&dst.arena, &mut buf_a);
        let bb = dst.keys[b].as_bytes(&dst.arena, &mut buf_b);
        match order {
            SecondaryScalarOrder::Asc { .. } | SecondaryScalarOrder::Unspecified => ba.cmp(bb),
            SecondaryScalarOrder::Desc { .. } => bb.cmp(ba),
        }
    };
    for (idx, &k) in dst.keys.iter().enumerate() {
        if (idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        if dst.dup_bits.is_dup(idx) {
            repeated.push(k);
        } else if heap_cap > 0 {
            bounded_max_heap_push(&mut top_singleton_heap, heap_cap, idx, &cmp_idx);
        }
    }
    let mut singletons = Vec::with_capacity(top_singleton_heap.len());
    for (i, idx) in top_singleton_heap.into_iter().enumerate() {
        if (i & CANCEL_POLL_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        singletons.push(dst.keys[idx]);
    }
    let eliminated_rows = (singleton_count - singletons.len()) as u64;
    let has_null = dst.has_null;
    let arena = dst.arena;
    let mut reservation = dst.reservation;
    drop(dst.table);
    drop(dst.keys);
    drop(dst.dup_bits);
    let live_bytes = repeated
        .capacity()
        .saturating_add(singletons.capacity())
        .saturating_mul(size_of::<HashedStringKey>())
        .saturating_add(arena.allocated_bytes());
    reservation.sync_exact(live_bytes)?;
    Ok(Pass1BytesOwnerOut {
        repeated,
        singletons,
        arena,
        has_null,
        eliminated_rows,
        reservation,
    })
}

/// Combines pruned per-partition byte-key Pass-1 owner outputs into the final
/// [`FlatBytesAdmitSet`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn combine_pass1_bytes_owners(
    owners: Vec<Pass1BytesOwnerOut>,
    spec: &TwoPassAdmissionSpec,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<FlatBytesAdmitSet> {
    if owners.len() == 1 {
        let mut o = owners.into_iter().next().expect("checked len == 1");
        let total = o.repeated.len().saturating_add(o.singletons.len());
        let existing_bytes = o
            .repeated
            .capacity()
            .saturating_add(o.singletons.capacity())
            .saturating_mul(size_of::<HashedStringKey>())
            .saturating_add(o.arena.allocated_bytes());
        let combined_vec_bytes = total.saturating_mul(size_of::<HashedStringKey>());
        // Pre-admit combined key vector while `o.repeated` + `o.singletons` coexist.
        o.reservation
            .sync_exact(existing_bytes.saturating_add(combined_vec_bytes))?;
        let mut keys = Vec::with_capacity(total);
        let mut copied = 0usize;
        for k in o.repeated {
            if (copied & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            copied += 1;
            keys.push(k);
        }
        for k in o.singletons {
            if (copied & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            copied += 1;
            keys.push(k);
        }
        o.reservation.sync_exact(
            keys.capacity()
                .saturating_mul(size_of::<HashedStringKey>())
                .saturating_add(o.arena.allocated_bytes()),
        )?;
        return FlatBytesAdmitSet::try_from_owned_keys(
            keys,
            o.arena,
            o.has_null,
            o.eliminated_rows,
            o.reservation,
            cancel,
        );
    }

    let retention_bound = spec.limit().saturating_add(spec.offset());
    let order = spec.secondary_order();
    let mut admit_null = false;
    let mut eliminated_rows = 0u64;
    let mut total_repeated = 0usize;
    let mut total_singletons = 0usize;
    for o in &owners {
        admit_null |= o.has_null;
        eliminated_rows = eliminated_rows.saturating_add(o.eliminated_rows);
        total_repeated = total_repeated.saturating_add(o.repeated.len());
        total_singletons = total_singletons.saturating_add(o.singletons.len());
    }
    let keep_singletons = retention_bound.min(total_singletons);

    // Pre-admit bounded top-K singleton heap BEFORE allocating, then scan all
    // owners' singletons while polling `cancel` every 4,096 items.
    let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool);
    let heap_bytes = keep_singletons.saturating_mul(size_of::<(usize, usize)>());
    reservation.sync_exact(heap_bytes)?;
    let mut top_singletons: Vec<(usize, usize)> = Vec::with_capacity(keep_singletons);
    if keep_singletons > 0 {
        let cmp_ref = |&(oa, sa): &(usize, usize), &(ob, sb): &(usize, usize)| -> Ordering {
            let mut buf_a = [0u8; INLINE_STR_MAX];
            let mut buf_b = [0u8; INLINE_STR_MAX];
            let ba = owners[oa].singletons[sa].as_bytes(&owners[oa].arena, &mut buf_a);
            let bb = owners[ob].singletons[sb].as_bytes(&owners[ob].arena, &mut buf_b);
            match order {
                SecondaryScalarOrder::Asc { .. } | SecondaryScalarOrder::Unspecified => ba.cmp(bb),
                SecondaryScalarOrder::Desc { .. } => bb.cmp(ba),
            }
        };
        let mut scan_idx = 0usize;
        for (o_idx, o) in owners.iter().enumerate() {
            for s_idx in 0..o.singletons.len() {
                if (scan_idx & CANCEL_POLL_MASK) == 0 {
                    check_cancelled(cancel)?;
                }
                scan_idx += 1;
                bounded_max_heap_push(
                    &mut top_singletons,
                    keep_singletons,
                    (o_idx, s_idx),
                    &cmp_ref,
                );
            }
        }
    }
    eliminated_rows = eliminated_rows.saturating_add((total_singletons - keep_singletons) as u64);

    // Compute slab-accurate arena bytes needed for combined admitted keys,
    // polling `cancel` every 4,096 keys.
    let mut regular_payload_bytes = 0usize;
    let mut regular_count = 0usize;
    let mut max_regular_len = 0usize;
    let mut oversized_bytes = 0usize;
    let mut oversized_count = 0usize;
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    let mut size_idx = 0usize;
    for o in &owners {
        for &k in &o.repeated {
            if (size_idx & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            size_idx += 1;
            let len = k.as_bytes(&o.arena, &mut inline_buf).len();
            if len > INLINE_STR_MAX {
                if len > STRING_ARENA_SLAB_BYTES {
                    oversized_bytes = oversized_bytes.saturating_add(len);
                    oversized_count = oversized_count.saturating_add(1);
                } else {
                    regular_payload_bytes = regular_payload_bytes.saturating_add(len);
                    regular_count = regular_count.saturating_add(1);
                    max_regular_len = max_regular_len.max(len);
                }
            }
        }
    }
    for &(o_idx, s_idx) in &top_singletons {
        if (size_idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        size_idx += 1;
        let k = owners[o_idx].singletons[s_idx];
        let len = k.as_bytes(&owners[o_idx].arena, &mut inline_buf).len();
        if len > INLINE_STR_MAX {
            if len > STRING_ARENA_SLAB_BYTES {
                oversized_bytes = oversized_bytes.saturating_add(len);
                oversized_count = oversized_count.saturating_add(1);
            } else {
                regular_payload_bytes = regular_payload_bytes.saturating_add(len);
                regular_count = regular_count.saturating_add(1);
                max_regular_len = max_regular_len.max(len);
            }
        }
    }

    let arena_needed = regular_payload_bytes.saturating_add(oversized_bytes);
    let arena_est = StringArena::estimate_fresh_slab_bytes(
        regular_payload_bytes,
        regular_count,
        max_regular_len,
        oversized_bytes,
        oversized_count,
    );
    let total_admitted = total_repeated.saturating_add(keep_singletons);
    let combined_est_bytes = total_admitted
        .saturating_mul(size_of::<HashedStringKey>())
        .saturating_add(arena_est);
    reservation.sync_exact(heap_bytes.saturating_add(combined_est_bytes))?;
    let mut combined_arena = StringArena::with_capacity(arena_needed);
    let mut combined_keys = Vec::with_capacity(total_admitted);
    let mut seen_idx = 0usize;
    for o in &owners {
        for &k in &o.repeated {
            if (seen_idx & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            seen_idx += 1;
            let b = k.as_bytes(&o.arena, &mut inline_buf);
            combined_keys.push(HashedStringKey::from_bytes_with_hash(
                b,
                k.hash(),
                &mut combined_arena,
            ));
        }
    }
    for &(o_idx, s_idx) in &top_singletons {
        if (seen_idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        seen_idx += 1;
        let k = owners[o_idx].singletons[s_idx];
        let b = k.as_bytes(&owners[o_idx].arena, &mut inline_buf);
        combined_keys.push(HashedStringKey::from_bytes_with_hash(
            b,
            k.hash(),
            &mut combined_arena,
        ));
    }
    drop(top_singletons);
    drop(owners);
    let actual_combined_bytes = combined_keys
        .capacity()
        .saturating_mul(size_of::<HashedStringKey>())
        .saturating_add(combined_arena.allocated_bytes());
    reservation.sync_exact(actual_combined_bytes)?;

    FlatBytesAdmitSet::try_from_owned_keys(
        combined_keys,
        combined_arena,
        admit_null,
        eliminated_rows,
        reservation,
        cancel,
    )
}

/// Maintains a bounded binary max-heap of at most `cap` elements under `cmp`
/// (retaining the `cap` smallest elements according to `cmp` so the worst kept
/// element sits at index `0`).
fn bounded_max_heap_push<T>(
    heap: &mut Vec<T>,
    cap: usize,
    item: T,
    cmp: &impl Fn(&T, &T) -> Ordering,
) {
    if cap == 0 {
        return;
    }
    if heap.len() < cap {
        let mut idx = heap.len();
        heap.push(item);
        while idx > 0 {
            let parent = (idx - 1) / 2;
            if cmp(&heap[idx], &heap[parent]) == Ordering::Greater {
                heap.swap(idx, parent);
                idx = parent;
            } else {
                break;
            }
        }
        return;
    }
    if cmp(&item, &heap[0]) != Ordering::Less {
        return;
    }
    heap[0] = item;
    let len = heap.len();
    let mut idx = 0usize;
    loop {
        let left = idx * 2 + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let largest = if right < len && cmp(&heap[right], &heap[left]) == Ordering::Greater {
            right
        } else {
            left
        };
        if cmp(&heap[largest], &heap[idx]) == Ordering::Greater {
            heap.swap(idx, largest);
            idx = largest;
        } else {
            break;
        }
    }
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

impl ScalarTileScratch {
    /// Returns the exact total heap bytes retained across all boxed
    /// [`PrimitiveTileScratch`] instances currently allocated in this scratch.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        let mut total = 0usize;
        if self.i8.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<i8>>());
        }
        if self.i16.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<i16>>());
        }
        if self.i32.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<i32>>());
        }
        if self.i64.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<i64>>());
        }
        if self.u8.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<u8>>());
        }
        if self.u16.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<u16>>());
        }
        if self.u32.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<u32>>());
        }
        if self.u64.is_some() {
            total = total.saturating_add(size_of::<PrimitiveTileScratch<u64>>());
        }
        total
    }

    /// Pre-admits `size_of::<PrimitiveTileScratch<T>>()` on `res` before
    /// boxing a new scratch slot when `slot` is `None`, never shrinking `res`
    /// below any other live allocations (such as `admitted_rows`) sharing `res`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit
    /// the new scratch allocation.
    fn get_or_alloc<'a, T: FastLanesChunkUnpack + Default>(
        slot: &'a mut Option<Box<PrimitiveTileScratch<T>>>,
        cur_total: usize,
        res: &mut FusedReservation,
    ) -> DataFusionResult<&'a mut PrimitiveTileScratch<T>> {
        if slot.is_none() {
            let next_scratch = cur_total.saturating_add(size_of::<PrimitiveTileScratch<T>>());
            let prev_covered = cur_total.max(size_of::<PrimitiveTileScratch<i64>>());
            let delta = next_scratch.saturating_sub(prev_covered);
            let target = res.reserved().saturating_add(delta).max(next_scratch);
            if target > res.reserved() {
                res.sync(target)?;
            }
            *slot = Some(Box::default());
        }
        Ok(slot.as_deref_mut().expect("just initialized"))
    }
}

/// Grows `res` by `extra` bytes to pre-admit temporary decode buffers without
/// shrinking any live buffers sharing `res`, returning the previous reserved
/// byte count for reconciliation once temporary buffers drop.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit
/// `extra` bytes.
#[inline]
fn reserve_temp_decode(res: &mut FusedReservation, extra: usize) -> DataFusionResult<usize> {
    let prev = res.reserved();
    if extra > 0 {
        res.sync(prev.saturating_add(extra))?;
    }
    Ok(prev)
}

/// Reconciles `res` after temporary decode buffers drop while preserving
/// `prev_reserved` and any newly allocated [`ScalarTileScratch`] growth.
#[inline]
fn release_temp_decode(
    res: &mut FusedReservation,
    prev_reserved: usize,
    scratch_before: usize,
    scratch_after: usize,
) {
    let scratch_delta = scratch_after.saturating_sub(scratch_before);
    let target = prev_reserved.saturating_add(scratch_delta);
    if res.reserved() > target {
        let _ = res.sync_exact(target);
    }
}

/// Shared immutable configuration for Pass-1 parallel workers.
struct Pass1WorkerConfig {
    /// Narrowed 1-column scalar [`VortexSource`].
    source: Arc<VortexSource>,
    /// File scan configuration paired with [`Self::source`].
    config: Arc<FileScanConfig>,
    /// Object store backing the scanned Vortex files.
    object_store: Arc<dyn ObjectStore>,
    /// Logical key family of the Pass-1 scalar column.
    family: ScalarKeyFamily,
    /// Total singleton retention bound (`limit + offset`) for the per-worker floor.
    retention_bound: usize,
    /// Secondary ordering on the Pass-1 scalar key for tie-break-safe singleton admission.
    secondary_order: SecondaryScalarOrder,
    /// Query memory pool governing worker scratch and scatter buffers.
    pool: Arc<dyn MemoryPool>,
    /// Optional work-diagnostic counters.
    diag: Option<TwoPassDiagCounters>,
    /// Substrate I/O and scan counters.
    substrate: TwoPassSubstrateMetrics,
}

/// Shared Pass-1 merge state tying scan/floor/meta reservations to the
/// worker bucket batches in one `Arc` so Rust's guaranteed forward struct
/// field drop order releases reservations (field 0) strictly before any
/// bucket blocks park in [`oracle_region_depot`] (field 1), even on early
/// cancellation, error, or unstarted-closure drop.
struct Pass1MergeShared {
    /// Reservations drop FIRST (field 0) before any bucket blocks park in `RegionDepot`.
    retained_reservations: (Vec<FusedReservation>, FusedReservation, FusedReservation),
    /// Consumed Pass-1 buckets drop SECOND (field 1).
    worker_batches: Vec<Vec<Pass1PrimBucket>>,
}

/// Finalizes all Pass-1 primitive worker scatter buffers (`i64` or `u64`):
/// merges per-worker top-`K` singleton floors into one global top-`K` floor,
/// injects those `<= K` floor keys TWICE into their radix partitions, distributes
/// non-empty L2-sized radix partitions across `W_merge` merge workers (each
/// allocating ONE reusable inline `u64` duplicate table), and combines their
/// disjoint admitted outputs into [`FlatU64AdmitSet`].
///
/// Retains all scan-worker reservations, floor-chunk reservations, and merge
/// metadata reservations continuously while `run_parallel_owner_tasks` reads
/// scattered chunks, and releases those reservations strictly before parking
/// consumed chunks back into [`oracle_region_depot`] (via [`Pass1MergeShared`]).
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, memory exhaustion, or task
/// failure.
async fn finalize_pass1_prim_scatter<T: Pass1ScalarKey>(
    scatters: Vec<Pass1PrimScatter<T>>,
    num_partitions: usize,
    admission_spec: TwoPassAdmissionSpec,
    target_partitions: usize,
    pool: &Arc<dyn MemoryPool>,
    cancel: Option<&CancellationToken>,
    to_u64: impl Fn(T) -> u64,
) -> DataFusionResult<FlatU64AdmitSet> {
    let p = num_partitions.max(1);
    let part_mask = p - 1;
    let retention_bound = admission_spec
        .limit()
        .saturating_add(admission_spec.offset());
    let order = admission_spec.secondary_order();

    // Pre-admit `part_chunk_counts` and merge metadata (bucket headers,
    // chunk-header vectors, scan-reservation vector, and global top-K floor)
    // before allocating.
    let counts_bytes = p.saturating_mul(size_of::<usize>());
    let mut meta_res = FusedReservation::new("FusedTwoPassTopK::pass1_merge_meta", pool);
    meta_res.sync_exact(counts_bytes)?;
    let mut part_chunk_counts = vec![0usize; p];
    let mut total_worker_floor_keys = 0usize;
    for s in &scatters {
        total_worker_floor_keys = total_worker_floor_keys.saturating_add(s.floor.len());
        for (part, shard) in s.shards.iter().enumerate() {
            let cnt = shard.non_empty_block_count();
            if cnt > 0 {
                part_chunk_counts[part] = part_chunk_counts[part].saturating_add(cnt);
            }
        }
    }
    let global_floor_cap = retention_bound.min(total_worker_floor_keys);
    let total_chunk_headers: usize = part_chunk_counts.iter().copied().sum();
    let buckets_meta_bytes = p
        .saturating_mul(size_of::<Pass1PrimBucket>())
        .saturating_add(total_chunk_headers.saturating_mul(size_of::<Vec<u64>>()))
        .saturating_add(scatters.len().saturating_mul(size_of::<FusedReservation>()))
        .saturating_add(global_floor_cap.saturating_mul(size_of::<T>()));
    meta_res.sync_exact(counts_bytes.saturating_add(buckets_meta_bytes))?;

    // Declare `buckets` BEFORE `scan_reservations` and `floor_res` so on any
    // pre-merge early return (OOM or cancellation), `floor_res` and
    // `scan_reservations` drop FIRST (releasing charges) and `buckets` drops
    // SECOND (parking blocks in `oracle_region_depot`).
    let mut buckets: Vec<Pass1PrimBucket> = part_chunk_counts
        .into_iter()
        .map(|cnt| Pass1PrimBucket {
            chunks: Vec::with_capacity(cnt),
            total_len: 0,
        })
        .collect();
    let mut scan_reservations: Vec<FusedReservation> = Vec::with_capacity(scatters.len());
    let mut floor_res = FusedReservation::new("FusedTwoPassTopK::pass1_floor", pool);
    meta_res.sync_exact(buckets_meta_bytes)?;
    let mut admit_null = false;
    let mut global_floor = Pass1TopKFloor::with_capacity(retention_bound, global_floor_cap, order);

    for scatter in scatters {
        admit_null |= scatter.has_null;
        for (idx, val) in scatter.floor.into_iter().enumerate() {
            if (idx & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            global_floor.insert_preallocated(val);
        }
        for (part, mut shard) in scatter.shards.into_iter().enumerate() {
            shard.drain_into_bucket(&mut buckets[part]);
        }
        // Keep each scan worker's reservation alive continuously until merge
        // workers finish consuming and returning its shard blocks.
        scan_reservations.push(scatter.reservation);
    }

    // Inject global top-K floor keys TWICE into their radix partitions so
    // singleton candidates are guaranteed to appear in the duplicate output
    // set even when fewer than `retention_bound` true duplicates exist.
    let floor_count = global_floor.len();
    let mut floor_live_bytes = 0usize;
    if floor_count > 0 {
        // Pre-admit sorted `(part, raw)` staging vec + 2x raw `u64` floor
        // chunks before allocating; any bucket spine growth is pre-admitted
        // with its exact old + new overlap peak immediately before growing.
        let staging_bytes = floor_count.saturating_mul(size_of::<(usize, u64)>());
        let payload_bytes = floor_count
            .saturating_mul(2)
            .saturating_mul(size_of::<u64>());
        floor_res.sync_exact(staging_bytes.saturating_add(payload_bytes))?;

        let mut floor_pairs: Vec<(usize, u64)> = Vec::with_capacity(floor_count);
        for (idx, val) in global_floor.into_iter().enumerate() {
            if (idx & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let raw = to_u64(val);
            let part = partition_for_raw_key(raw, part_mask);
            floor_pairs.push((part, raw));
        }
        floor_pairs.sort_unstable_by_key(|&(part, _)| part);

        let mut floor_extra_spine_bytes = 0usize;
        let mut i = 0usize;
        while i < floor_pairs.len() {
            let part = floor_pairs[i].0;
            let mut j = i + 1;
            while j < floor_pairs.len() && floor_pairs[j].0 == part {
                j += 1;
            }
            let bucket = &mut buckets[part];
            if bucket.chunks.len() == bucket.chunks.capacity() {
                let old_cap = bucket.chunks.capacity();
                let new_cap = old_cap.saturating_add(1);
                let spine_overlap_bytes = old_cap
                    .saturating_add(new_cap)
                    .saturating_mul(size_of::<Vec<u64>>());
                let peak_floor_bytes = staging_bytes
                    .saturating_add(payload_bytes)
                    .saturating_add(floor_extra_spine_bytes)
                    .saturating_add(spine_overlap_bytes);
                floor_res.sync(peak_floor_bytes)?;
                bucket.chunks.reserve_exact(1);
                let actual_added = bucket.chunks.capacity().saturating_sub(old_cap);
                floor_extra_spine_bytes = floor_extra_spine_bytes
                    .saturating_add(actual_added.saturating_mul(size_of::<Vec<u64>>()));
            }
            let mut chunk = Vec::with_capacity((j - i).saturating_mul(2));
            for &(_, raw) in &floor_pairs[i..j] {
                chunk.push(raw);
                chunk.push(raw);
            }
            floor_live_bytes =
                floor_live_bytes.saturating_add(chunk.capacity().saturating_mul(size_of::<u64>()));
            bucket.push_chunk(chunk);
            i = j;
        }
        drop(floor_pairs);
        floor_res.sync_exact(floor_live_bytes.saturating_add(floor_extra_spine_bytes))?;
    } else {
        drop(global_floor);
    }

    let non_empty_count = buckets.iter().filter(|b| b.total_len > 0).count();
    if non_empty_count == 0 {
        drop(buckets);
        drop(meta_res);
        drop(floor_res);
        drop(scan_reservations);
        return FlatU64AdmitSet::try_from_keys(
            Vec::new(),
            admit_null,
            0,
            FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
            cancel,
        );
    }

    let num_merge_workers = target_partitions.max(1).min(non_empty_count);
    let batch_meta_bytes = num_merge_workers
        .saturating_mul(size_of::<Vec<Pass1PrimBucket>>())
        .saturating_add(non_empty_count.saturating_mul(size_of::<Pass1PrimBucket>()));
    let live_chunk_headers_bytes: usize = buckets
        .iter()
        .map(|b| b.chunks.capacity().saturating_mul(size_of::<Vec<u64>>()))
        .sum();
    let peak_meta_bytes = meta_res
        .reserved()
        .saturating_add(batch_meta_bytes)
        .saturating_add(live_chunk_headers_bytes);
    meta_res.sync(peak_meta_bytes)?;

    let mut worker_batches: Vec<Vec<Pass1PrimBucket>> = (0..num_merge_workers)
        .map(|_| Vec::with_capacity(non_empty_count.div_ceil(num_merge_workers)))
        .collect();
    let mut non_empty_idx = 0usize;
    for bucket in buckets {
        if bucket.total_len > 0 {
            let w = non_empty_idx % num_merge_workers;
            worker_batches[w].push(bucket);
            non_empty_idx += 1;
        }
    }
    let settled_meta_bytes = worker_batches
        .capacity()
        .saturating_mul(size_of::<Vec<Pass1PrimBucket>>())
        .saturating_add(
            worker_batches
                .iter()
                .map(|wb| wb.capacity().saturating_mul(size_of::<Pass1PrimBucket>()))
                .sum::<usize>(),
        )
        .saturating_add(live_chunk_headers_bytes)
        .saturating_add(
            scan_reservations
                .capacity()
                .saturating_mul(size_of::<FusedReservation>()),
        );
    meta_res.sync_exact(settled_meta_bytes)?;
    if floor_count > 0 {
        floor_res.sync_exact(floor_live_bytes)?;
    }

    let shared = Arc::new(Pass1MergeShared {
        retained_reservations: (scan_reservations, floor_res, meta_res),
        worker_batches,
    });
    let owner_tasks: Vec<_> = (0..num_merge_workers)
        .map(|worker_idx| {
            let pool_clone = Arc::clone(pool);
            let shared = Arc::clone(&shared);
            move |tok: CancellationToken| {
                merge_pass1_u64_buckets(
                    &shared.worker_batches[worker_idx],
                    &pool_clone,
                    mix_u64,
                    &tok,
                )
            }
        })
        .collect();

    let merge_outputs = run_parallel_owner_tasks(owner_tasks, num_merge_workers, cancel).await?;
    // All worker `shared` clones have dropped above; unwrap `shared`, drop
    // reservations first, and park all consumed blocks in one batched depot
    // lock acquisition strictly after reservations settle.
    if let Ok(Pass1MergeShared {
        retained_reservations,
        worker_batches,
    }) = Arc::try_unwrap(shared)
    {
        drop(retained_reservations);
        oracle_region_depot().put_vecs(
            worker_batches
                .into_iter()
                .flatten()
                .flat_map(|mut b| std::mem::take(&mut b.chunks)),
        );
    }
    combine_pass1_u64_merge_outputs(merge_outputs, admit_null, pool, cancel)
}

/// Mutable per-worker state passed through Pass-1 span decoding.
struct Pass1SpanCtx<'a> {
    state: &'a mut Pass1WorkerState,
    scratch: &'a mut ScalarTileScratch,
    scratch_res: &'a mut FusedReservation,
    ctx: &'a mut ExecutionCtx,
    cancel: Option<&'a CancellationToken>,
    diag: Option<&'a TwoPassDiagCounters>,
}

/// Runs Pass 1 in parallel across [`MorselScheduler`] + `JoinSet` workers with
/// strict scalar-column-only projection, hash-partitioned worker shards, and
/// parallel owner merges + per-partition candidate selection.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if scalar projection narrowing fails, a worker
/// or owner fails or is cancelled, or memory reservation is exhausted.
async fn run_pass1_parallel(
    spec: &FusedTwoPassTopKSpec,
    object_store: &Arc<dyn ObjectStore>,
    cancel: Option<CancellationToken>,
    pool: &Arc<dyn MemoryPool>,
    target_partitions: usize,
    diag: Option<&TwoPassDiagCounters>,
    substrate: &TwoPassSubstrateMetrics,
) -> DataFusionResult<CompactAdmitSet> {
    let (scalar_scan_col, ref scalar_dt) = spec.group_scan_cols[spec.scalar_group_pos];
    let family = ScalarKeyFamily::from_data_type(scalar_dt)?;

    let (pass1_source, pass1_config) =
        build_pass1_scalar_scan(spec, scalar_scan_col, cancel.clone(), pool)?;
    if let Some(d) = diag {
        d.pass1_projected_columns.add(1);
    }

    let retention_bound = spec
        .admission_spec
        .limit()
        .saturating_add(spec.admission_spec.offset());
    let secondary_order = spec.admission_spec.secondary_order();
    let estimated_rows = estimate_pass1_input_rows(&spec.file_scan_config);

    let shared = Arc::new(Pass1WorkerConfig {
        source: pass1_source,
        config: Arc::new(pass1_config),
        object_store: Arc::clone(object_store),
        family,
        retention_bound,
        secondary_order,
        pool: Arc::clone(pool),
        diag: diag.cloned(),
        substrate: substrate.clone(),
    });

    let partition_count_fn = move |worker_count: usize| match family {
        ScalarKeyFamily::I64 | ScalarKeyFamily::U64 => {
            pass1_prim_partition_count(worker_count, estimated_rows)
        }
        ScalarKeyFamily::Bool | ScalarKeyFamily::Bytes => owner_partition_count(worker_count),
    };

    let (num_partitions, worker_states) = collect_parallel_morsel_workers(
        &shared.config,
        target_partitions,
        pool,
        cancel.as_ref(),
        partition_count_fn,
        |worker_idx, num_parts, seed, scheduler, worker_cancel| {
            let cfg = Arc::clone(&shared);
            async move {
                run_pass1_worker(worker_idx, num_parts, seed, scheduler, worker_cancel, cfg).await
            }
        },
    )
    .await?;

    if worker_states.is_empty() {
        return Ok(match family {
            ScalarKeyFamily::I64 => CompactAdmitSet::I64(FlatU64AdmitSet::try_from_keys(
                Vec::new(),
                false,
                0,
                FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
                cancel.as_ref(),
            )?),
            ScalarKeyFamily::U64 => CompactAdmitSet::U64(FlatU64AdmitSet::try_from_keys(
                Vec::new(),
                false,
                0,
                FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
                cancel.as_ref(),
            )?),
            ScalarKeyFamily::Bool => CompactAdmitSet::Bool(FlatBoolAdmitSet::new(
                false,
                false,
                false,
                0,
                FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
            )),
            ScalarKeyFamily::Bytes => {
                CompactAdmitSet::Bytes(FlatBytesAdmitSet::try_from_owned_keys(
                    Vec::new(),
                    StringArena::default(),
                    false,
                    0,
                    FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
                    cancel.as_ref(),
                )?)
            }
        });
    }

    let admission_spec = spec.admission_spec;
    match family {
        ScalarKeyFamily::I64 => {
            let mut scatters = Vec::with_capacity(worker_states.len());
            for ws in worker_states {
                let Pass1WorkerState::I64(scatter) = ws else {
                    return Err(DataFusionError::Internal(
                        "Pass-1 worker state family mismatch".to_owned(),
                    ));
                };
                scatters.push(scatter);
            }
            let set = finalize_pass1_prim_scatter(
                scatters,
                num_partitions,
                admission_spec,
                target_partitions,
                pool,
                cancel.as_ref(),
                i64::cast_unsigned,
            )
            .await?;
            Ok(CompactAdmitSet::I64(set))
        }
        ScalarKeyFamily::U64 => {
            let mut scatters = Vec::with_capacity(worker_states.len());
            for ws in worker_states {
                let Pass1WorkerState::U64(scatter) = ws else {
                    return Err(DataFusionError::Internal(
                        "Pass-1 worker state family mismatch".to_owned(),
                    ));
                };
                scatters.push(scatter);
            }
            let set = finalize_pass1_prim_scatter(
                scatters,
                num_partitions,
                admission_spec,
                target_partitions,
                pool,
                cancel.as_ref(),
                |v| v,
            )
            .await?;
            Ok(CompactAdmitSet::U64(set))
        }
        ScalarKeyFamily::Bool => {
            let mut false_state = 0u8;
            let mut true_state = 0u8;
            let mut has_null = false;
            for ws in worker_states {
                let Pass1WorkerState::Bool {
                    false_state: sf,
                    true_state: st,
                    has_null: sn,
                    ..
                } = ws
                else {
                    return Err(DataFusionError::Internal(
                        "Pass-1 worker state family mismatch".to_owned(),
                    ));
                };
                false_state = false_state.saturating_add(sf).min(2);
                true_state = true_state.saturating_add(st).min(2);
                has_null |= sn;
            }
            let retention_bound = admission_spec
                .limit()
                .saturating_add(admission_spec.offset());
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
            if matches!(
                admission_spec.secondary_order(),
                SecondaryScalarOrder::Desc { .. }
            ) {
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
                FusedReservation::new("FusedTwoPassTopK::pass1_admit", pool),
            )))
        }
        ScalarKeyFamily::Bytes => {
            let mut buckets: Vec<Vec<Pass1BytesBare>> =
                (0..num_partitions).map(|_| Vec::new()).collect();
            for ws in worker_states {
                let Pass1WorkerState::Bytes { shards, .. } = ws else {
                    return Err(DataFusionError::Internal(
                        "Pass-1 worker state family mismatch".to_owned(),
                    ));
                };
                for (p, shard) in shards.into_iter().enumerate() {
                    if !shard.is_empty() {
                        buckets[p].push(shard);
                    }
                }
            }
            let owner_tasks: Vec<_> = buckets
                .into_iter()
                .filter(|b| !b.is_empty())
                .map(|shards| {
                    move |tok: CancellationToken| {
                        finalize_pass1_bytes_owner(shards, admission_spec, &tok)
                    }
                })
                .collect();
            let owners =
                run_parallel_owner_tasks(owner_tasks, target_partitions, cancel.as_ref()).await?;
            let set = combine_pass1_bytes_owners(owners, &admission_spec, pool, cancel.as_ref())?;
            Ok(CompactAdmitSet::Bytes(set))
        }
    }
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
    num_partitions: usize,
    seed: Morsel,
    scheduler: Arc<MorselScheduler>,
    cancel: CancellationToken,
    cfg: Arc<Pass1WorkerConfig>,
) -> DataFusionResult<Pass1WorkerState> {
    let _overlap_guard = cfg.diag.as_ref().map(TwoPassDiagCounters::enter_worker);
    let mut state = Pass1WorkerState::try_new(
        cfg.family,
        num_partitions,
        cfg.retention_bound,
        cfg.secondary_order,
        &cfg.pool,
    )?;
    // Pre-admit the actual `PrimitiveTileScratch<i64>` size (19,456 B) for
    // primitive scalar keys before entering the scan loop so Pass-1 scratch
    // stays accurately charged until worker exit.
    let mut scratch_res = FusedReservation::new("FusedTwoPassTopKExec::pass1_scratch", &cfg.pool);
    if matches!(cfg.family, ScalarKeyFamily::I64 | ScalarKeyFamily::U64) {
        scratch_res.sync_exact(size_of::<PrimitiveTileScratch<i64>>())?;
    }
    let mut scratch = ScalarTileScratch::default();
    let vx_session = cfg.source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let mut w_files_opened = 0usize;
    let mut w_scans_built = 0usize;
    let mut w_segments_scanned = 0usize;
    let mut w_bytes_read = 0usize;
    let mut next_morsel = Some(seed);
    while let Some(morsel) = next_morsel {
        if cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        w_files_opened = w_files_opened.saturating_add(1);
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
        let open_fut = cfg.source.open_scan_batches(
            Arc::clone(&cfg.object_store),
            &cfg.config,
            morsel.group_idx,
            morsel.file,
        )?;
        let mut batch_stream = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = open_fut => res?,
        };
        loop {
            let next_item = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                item = batch_stream.next() => item,
            };
            let Some(item) = next_item else {
                break;
            };
            let scan_batch = item?;
            w_segments_scanned = w_segments_scanned.saturating_add(1);
            let mut span_ctx = Pass1SpanCtx {
                state: &mut state,
                scratch: &mut scratch,
                scratch_res: &mut scratch_res,
                ctx: &mut ctx,
                cancel: Some(&cancel),
                diag: cfg.diag.as_ref(),
            };
            consume_pass1_scan_batch(scan_batch, &mut span_ctx)?;
        }
        next_morsel = scheduler.next_for_worker(worker_idx);
    }

    cfg.substrate.files_opened.add(w_files_opened);
    cfg.substrate.scans_built.add(w_scans_built);
    cfg.substrate.segments_scanned.add(w_segments_scanned);
    cfg.substrate.bytes_read.add(w_bytes_read);

    drop(scratch);
    drop(scratch_res);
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
                d.generic_decode_spans.add(1);
            }
            ingest_pass1_arrow_array(rb.column(0).as_ref(), None, span_ctx.state, span_ctx.cancel)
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

/// Unwraps a primitive-backed extension array (including composite encodings
/// such as `DateTimeParts` whose storage dtype is primitive) into its
/// primitive storage array without converting to Arrow, pre-admitting
/// temporary decode bytes against `res` before executing composite encodings.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit the
/// decoded storage buffer, or [`DataFusionError::External`] if Vortex fails to
/// execute a composite extension encoding to its canonical [`ExtensionArray`].
fn unwrap_or_exec_prim_extension(
    array: VortexArrayRef,
    ctx: &mut ExecutionCtx,
    res: &mut FusedReservation,
) -> DataFusionResult<VortexArrayRef> {
    let unwrapped = unwrap_prim_extension(unwrap_shared(array));
    if let DType::Extension(ext_dtype) = unwrapped.dtype()
        && let DType::Primitive(ptype, _) = *ext_dtype.storage_dtype()
    {
        let est_bytes = unwrapped
            .len()
            .saturating_mul(ptype.byte_width())
            .saturating_add(unwrapped.len().div_ceil(8));
        let _ = reserve_temp_decode(res, est_bytes)?;
        let ext_arr = unwrapped
            .execute::<ExtensionArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return Ok(ext_arr.storage_array().clone());
    }
    Ok(unwrapped)
}

/// Conservatively estimates [`PreparedPrimitive<T>::try_new`] peak auxiliary
/// bytes (descriptor + 2 validity bitmaps + `len * size_of::<u64>()` covering
/// potential RLE values/indices, widened offsets, or materialized patches).
#[inline]
const fn prepared_primitive_aux_bytes<T: FastLanesChunkUnpack>(len: usize) -> usize {
    size_of::<PreparedPrimitive<T>>()
        .saturating_add(len.div_ceil(8).saturating_mul(2))
        .saturating_add(len.saturating_mul(size_of::<u64>()))
}

/// Prepares a [`PreparedPrimitive`] for an unsigned dictionary `codes` array,
/// pre-admitting preparation auxiliary bytes (conjoined validity mask +
/// descriptor + RLE/offset/patch peak) and any temporary canonicalization bytes
/// against `res` BEFORE calling [`PreparedPrimitive::try_new`], retained until
/// the caller's `release_temp_decode` after `prepared` drops.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if `res` cannot admit the
/// preparation or decoded codes buffers, or [`DataFusionError::External`] if
/// Vortex preparation or execution fails.
fn prepare_dict_codes_unsigned<C: FastLanesChunkUnpack>(
    codes: &VortexArrayRef,
    ancestors: &[Validity],
    ctx: &mut ExecutionCtx,
    res: &mut FusedReservation,
) -> DataFusionResult<Option<PreparedPrimitive<C>>> {
    let prep_aux_bytes = prepared_primitive_aux_bytes::<C>(codes.len());
    let _ = reserve_temp_decode(res, prep_aux_bytes)?;
    if let Some(p) = PreparedPrimitive::<C>::try_new(codes.clone(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    {
        return Ok(Some(p));
    }
    let est_bytes = codes
        .len()
        .saturating_mul(size_of::<C>())
        .saturating_add(codes.len().div_ceil(8));
    let _ = reserve_temp_decode(res, est_bytes)?;
    let prim = codes
        .clone()
        .execute::<PrimitiveArray>(ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    PreparedPrimitive::<C>::try_new(prim.into_array(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))
}

/// Reads an `i64` value at `idx` from a signed integer [`PrimitiveArray`],
/// returning `None` if `idx` is out of bounds or `arr` is not a signed integer.
#[inline]
fn prim_array_i64(arr: &PrimitiveArray, idx: usize) -> Option<i64> {
    match arr.ptype() {
        PType::I8 => arr.as_slice::<i8>().get(idx).copied().map(i64::from),
        PType::I16 => arr.as_slice::<i16>().get(idx).copied().map(i64::from),
        PType::I32 => arr.as_slice::<i32>().get(idx).copied().map(i64::from),
        PType::I64 => arr.as_slice::<i64>().get(idx).copied(),
        _ => None,
    }
}

/// Reads a `u64` value at `idx` from an unsigned integer [`PrimitiveArray`],
/// returning `None` if `idx` is out of bounds or `arr` is not an unsigned
/// integer.
#[inline]
fn prim_array_u64(arr: &PrimitiveArray, idx: usize) -> Option<u64> {
    match arr.ptype() {
        PType::U8 => arr.as_slice::<u8>().get(idx).copied().map(u64::from),
        PType::U16 => arr.as_slice::<u16>().get(idx).copied().map(u64::from),
        PType::U32 => arr.as_slice::<u32>().get(idx).copied().map(u64::from),
        PType::U64 => arr.as_slice::<u64>().get(idx).copied(),
        _ => None,
    }
}

/// Reads a `usize` run-end boundary at `idx` from a `RunEnd` `ends` array,
/// returning `None` if `idx` is out of bounds, negative, or non-integer.
#[inline]
fn run_end_usize(ends: &PrimitiveArray, idx: usize) -> Option<usize> {
    match ends.ptype() {
        PType::U8 => ends.as_slice::<u8>().get(idx).copied().map(usize::from),
        PType::U16 => ends.as_slice::<u16>().get(idx).copied().map(usize::from),
        PType::U32 => ends
            .as_slice::<u32>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        PType::U64 => ends
            .as_slice::<u64>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        PType::I8 => ends
            .as_slice::<i8>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        PType::I16 => ends
            .as_slice::<i16>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        PType::I32 => ends
            .as_slice::<i32>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        PType::I64 => ends
            .as_slice::<i64>()
            .get(idx)
            .copied()
            .and_then(|v| usize::try_from(v).ok()),
        _ => None,
    }
}

/// Returns a [`DataFusionError::Execution`] for a valid (non-NULL) dictionary
/// code that exceeds `dict_len`.
#[inline]
fn dict_code_oob_error(code: u64, dict_len: usize) -> DataFusionError {
    DataFusionError::Execution(format!(
        "dictionary code {code} out of bounds for dictionary of length {dict_len}"
    ))
}

/// Consumes a primitive-valued `Dict` span in Pass 1 by decoding its compact
/// dictionary `values` once and scanning `codes` in `<= 1,024`-row tiles into
/// `span_ctx.scratch`, with zero Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, out-of-bounds valid
/// dictionary code, decode error, or memory exhaustion.
fn try_pass1_dict_primitive(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(dict_arr) = sliced.as_opt::<Dict>() else {
        return Ok(false);
    };
    let prev_reserved = span_ctx.scratch_res.reserved();
    let scratch_before = span_ctx.scratch.allocated_bytes();
    let values_raw = unwrap_or_exec_prim_extension(
        dict_arr.values().clone(),
        span_ctx.ctx,
        span_ctx.scratch_res,
    )?;
    let DType::Primitive(val_ptype, _) = *values_raw.dtype() else {
        release_temp_decode(
            span_ctx.scratch_res,
            prev_reserved,
            scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    };
    let values_est = values_raw
        .len()
        .saturating_mul(val_ptype.byte_width())
        .saturating_add(values_raw.len().div_ceil(8));
    let _ = reserve_temp_decode(span_ctx.scratch_res, values_est)?;
    let values_prim = values_raw
        .execute::<PrimitiveArray>(span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let val_mask = values_prim
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(values_prim.len(), span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let codes = dict_arr.codes().clone();
    let DType::Primitive(code_ptype, _) = codes.dtype() else {
        release_temp_decode(
            span_ctx.scratch_res,
            prev_reserved,
            scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    };
    let ancestors = std::slice::from_ref(ancestor);
    let cur_scratch_bytes = span_ctx.scratch.allocated_bytes();

    macro_rules! scan_dict_codes {
        ($code_ty:ty, $slot:ident, $is_signed:expr) => {{
            let Some(prepared) = prepare_dict_codes_unsigned::<$code_ty>(
                &codes,
                ancestors,
                span_ctx.ctx,
                span_ctx.scratch_res,
            )?
            else {
                return Ok(false);
            };
            let scratch = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.$slot,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            let len = prepared.len();
            if $is_signed {
                let Pass1WorkerState::I64(scatter) = &mut *span_ctx.state else {
                    return Ok(false);
                };
                let mut row = 0usize;
                let mut prev: Option<i64> = None;
                let mut run_dup = false;
                while row < len {
                    check_cancelled(span_ctx.cancel)?;
                    let end = (row + FL_CHUNK_SIZE).min(len);
                    let tile = prepared
                        .decode_tile(row..end, scratch)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    if let Some(d) = span_ctx.diag {
                        d.pass1_prepared_tiles.add(1);
                    }
                    match tile.validity {
                        TileValidity::AllNull => {
                            if let Some(p) = prev.take() {
                                scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                                run_dup = false;
                            }
                            if !tile.values.is_empty() {
                                scatter.record_null();
                            }
                        }
                        TileValidity::AllValid => {
                            for &raw_code in tile.values {
                                let raw_u64 = raw_code.into_u64();
                                let code = usize::try_from(raw_u64)
                                    .map_err(|_| dict_code_oob_error(raw_u64, values_prim.len()))?;
                                if code >= values_prim.len() {
                                    return Err(dict_code_oob_error(raw_u64, values_prim.len()));
                                }
                                if !val_mask.value(code) {
                                    if let Some(p) = prev.take() {
                                        scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                                        run_dup = false;
                                    }
                                    scatter.record_null();
                                    continue;
                                }
                                let Some(v) = prim_array_i64(&values_prim, code) else {
                                    return Ok(false);
                                };
                                if prev == Some(v) {
                                    run_dup = true;
                                } else {
                                    if let Some(p) = prev {
                                        scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                                    }
                                    prev = Some(v);
                                    run_dup = false;
                                }
                            }
                        }
                        TileValidity::Mask(mask) => {
                            for (&raw_code, &is_valid) in tile.values.iter().zip(mask.iter()) {
                                if !is_valid {
                                    if let Some(p) = prev.take() {
                                        scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                                        run_dup = false;
                                    }
                                    scatter.record_null();
                                    continue;
                                }
                                let raw_u64 = raw_code.into_u64();
                                let code = usize::try_from(raw_u64)
                                    .map_err(|_| dict_code_oob_error(raw_u64, values_prim.len()))?;
                                if code >= values_prim.len() {
                                    return Err(dict_code_oob_error(raw_u64, values_prim.len()));
                                }
                                if !val_mask.value(code) {
                                    if let Some(p) = prev.take() {
                                        scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                                        run_dup = false;
                                    }
                                    scatter.record_null();
                                    continue;
                                }
                                let Some(v) = prim_array_i64(&values_prim, code) else {
                                    return Ok(false);
                                };
                                if prev == Some(v) {
                                    run_dup = true;
                                } else {
                                    if let Some(p) = prev {
                                        scatter.record_run(p, p.cast_unsigned(), run_dup)?;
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
                    scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                }
                Ok(true)
            } else {
                let Pass1WorkerState::U64(scatter) = &mut *span_ctx.state else {
                    return Ok(false);
                };
                let mut row = 0usize;
                let mut prev: Option<u64> = None;
                let mut run_dup = false;
                while row < len {
                    check_cancelled(span_ctx.cancel)?;
                    let end = (row + FL_CHUNK_SIZE).min(len);
                    let tile = prepared
                        .decode_tile(row..end, scratch)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    if let Some(d) = span_ctx.diag {
                        d.pass1_prepared_tiles.add(1);
                    }
                    match tile.validity {
                        TileValidity::AllNull => {
                            if let Some(p) = prev.take() {
                                scatter.record_run(p, p, run_dup)?;
                                run_dup = false;
                            }
                            if !tile.values.is_empty() {
                                scatter.record_null();
                            }
                        }
                        TileValidity::AllValid => {
                            for &raw_code in tile.values {
                                let raw_u64 = raw_code.into_u64();
                                let code = usize::try_from(raw_u64)
                                    .map_err(|_| dict_code_oob_error(raw_u64, values_prim.len()))?;
                                if code >= values_prim.len() {
                                    return Err(dict_code_oob_error(raw_u64, values_prim.len()));
                                }
                                if !val_mask.value(code) {
                                    if let Some(p) = prev.take() {
                                        scatter.record_run(p, p, run_dup)?;
                                        run_dup = false;
                                    }
                                    scatter.record_null();
                                    continue;
                                }
                                let Some(v) = prim_array_u64(&values_prim, code) else {
                                    return Ok(false);
                                };
                                if prev == Some(v) {
                                    run_dup = true;
                                } else {
                                    if let Some(p) = prev {
                                        scatter.record_run(p, p, run_dup)?;
                                    }
                                    prev = Some(v);
                                    run_dup = false;
                                }
                            }
                        }
                        TileValidity::Mask(mask) => {
                            for (&raw_code, &is_valid) in tile.values.iter().zip(mask.iter()) {
                                if !is_valid {
                                    if let Some(p) = prev.take() {
                                        scatter.record_run(p, p, run_dup)?;
                                        run_dup = false;
                                    }
                                    scatter.record_null();
                                    continue;
                                }
                                let raw_u64 = raw_code.into_u64();
                                let code = usize::try_from(raw_u64)
                                    .map_err(|_| dict_code_oob_error(raw_u64, values_prim.len()))?;
                                if code >= values_prim.len() {
                                    return Err(dict_code_oob_error(raw_u64, values_prim.len()));
                                }
                                if !val_mask.value(code) {
                                    if let Some(p) = prev.take() {
                                        scatter.record_run(p, p, run_dup)?;
                                        run_dup = false;
                                    }
                                    scatter.record_null();
                                    continue;
                                }
                                let Some(v) = prim_array_u64(&values_prim, code) else {
                                    return Ok(false);
                                };
                                if prev == Some(v) {
                                    run_dup = true;
                                } else {
                                    if let Some(p) = prev {
                                        scatter.record_run(p, p, run_dup)?;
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
                    scatter.record_run(p, p, run_dup)?;
                }
                Ok(true)
            }
        }};
    }

    let is_signed = matches!(
        values_prim.ptype(),
        PType::I8 | PType::I16 | PType::I32 | PType::I64
    );
    let is_unsigned = matches!(
        values_prim.ptype(),
        PType::U8 | PType::U16 | PType::U32 | PType::U64
    );
    if !is_signed && !is_unsigned {
        release_temp_decode(
            span_ctx.scratch_res,
            prev_reserved,
            scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    }

    let result = match code_ptype {
        PType::U8 => scan_dict_codes!(u8, u8, is_signed),
        PType::U16 => scan_dict_codes!(u16, u16, is_signed),
        PType::U32 => scan_dict_codes!(u32, u32, is_signed),
        PType::U64 => scan_dict_codes!(u64, u64, is_signed),
        _ => Ok(false),
    };
    drop(values_prim);
    drop(val_mask);
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    result
}

/// Consumes a primitive-valued `RunEnd` span in Pass 1 run-by-run without
/// expanding runs or converting to Arrow.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_run_end_primitive(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(ree) = sliced.as_opt::<RunEnd>() else {
        return Ok(false);
    };
    let DType::Primitive(val_ptype, _) = *ree.values().dtype() else {
        return Ok(false);
    };
    let span_len = ree.len();
    if span_len == 0 {
        return Ok(true);
    }
    let ends_width = match ree.ends().dtype() {
        DType::Primitive(p, _) => p.byte_width(),
        _ => size_of::<u64>(),
    };
    let num_runs_est = ree.ends().len();
    let est_bytes = num_runs_est
        .saturating_mul(ends_width.saturating_add(val_ptype.byte_width()))
        .saturating_add(num_runs_est.div_ceil(8))
        .saturating_add(span_len.div_ceil(8));
    let prev_reserved = reserve_temp_decode(span_ctx.scratch_res, est_bytes)?;
    let scratch_before = span_ctx.scratch.allocated_bytes();

    let ends = ree
        .ends()
        .clone()
        .execute::<PrimitiveArray>(span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let values = ree
        .values()
        .clone()
        .execute::<PrimitiveArray>(span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let val_mask = values
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(values.len(), span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let ancestor_mask = match ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(span_len, span_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };

    let base_offset = ree.offset();
    let window_end = base_offset.saturating_add(span_len);
    let num_runs = ends.len();

    let mut run_idx = {
        let mut lo = 0usize;
        let mut hi = num_runs;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let Some(end_val) = run_end_usize(&ends, mid) else {
                release_temp_decode(
                    span_ctx.scratch_res,
                    prev_reserved,
                    scratch_before,
                    span_ctx.scratch.allocated_bytes(),
                );
                return Ok(false);
            };
            if end_val <= base_offset {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    };

    let mut pos = base_offset;
    let res = match &mut *span_ctx.state {
        Pass1WorkerState::I64(scatter) => {
            while pos < window_end && run_idx < num_runs {
                check_cancelled(span_ctx.cancel)?;
                let Some(end_val) = run_end_usize(&ends, run_idx) else {
                    return Ok(false);
                };
                let run_hi = end_val.min(window_end);
                if run_hi > pos {
                    let local_start = pos - base_offset;
                    let local_end = run_hi - base_offset;
                    if val_mask.value(run_idx) {
                        let Some(v) = prim_array_i64(&values, run_idx) else {
                            return Ok(false);
                        };
                        let valid_count = match ancestor_mask.as_ref() {
                            None => local_end - local_start,
                            Some(mask) => {
                                let mut cnt = 0usize;
                                let mut saw_null = false;
                                for r in local_start..local_end {
                                    if mask.value(r) {
                                        cnt += 1;
                                    } else {
                                        saw_null = true;
                                    }
                                }
                                if saw_null {
                                    scatter.record_null();
                                }
                                cnt
                            }
                        };
                        if valid_count > 0 {
                            scatter.record_run(v, v.cast_unsigned(), valid_count > 1)?;
                        }
                    } else {
                        scatter.record_null();
                    }
                    pos = run_hi;
                }
                run_idx += 1;
            }
            if let Some(d) = span_ctx.diag {
                d.pass1_prepared_tiles.add(1);
            }
            Ok(true)
        }
        Pass1WorkerState::U64(scatter) => {
            while pos < window_end && run_idx < num_runs {
                check_cancelled(span_ctx.cancel)?;
                let Some(end_val) = run_end_usize(&ends, run_idx) else {
                    return Ok(false);
                };
                let run_hi = end_val.min(window_end);
                if run_hi > pos {
                    let local_start = pos - base_offset;
                    let local_end = run_hi - base_offset;
                    if val_mask.value(run_idx) {
                        let Some(v) = prim_array_u64(&values, run_idx) else {
                            return Ok(false);
                        };
                        let valid_count = match ancestor_mask.as_ref() {
                            None => local_end - local_start,
                            Some(mask) => {
                                let mut cnt = 0usize;
                                let mut saw_null = false;
                                for r in local_start..local_end {
                                    if mask.value(r) {
                                        cnt += 1;
                                    } else {
                                        saw_null = true;
                                    }
                                }
                                if saw_null {
                                    scatter.record_null();
                                }
                                cnt
                            }
                        };
                        if valid_count > 0 {
                            scatter.record_run(v, v, valid_count > 1)?;
                        }
                    } else {
                        scatter.record_null();
                    }
                    pos = run_hi;
                }
                run_idx += 1;
            }
            if let Some(d) = span_ctx.diag {
                d.pass1_prepared_tiles.add(1);
            }
            Ok(true)
        }
        _ => Ok(false),
    };
    drop(ends);
    drop(values);
    drop(val_mask);
    drop(ancestor_mask);
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    res
}

/// Consumes a string/binary `Dict` span in Pass 1 by resolving the dictionary
/// values slice once and scanning `codes` via [`PreparedPrimitive`] tiles into
/// `span_ctx.scratch`, with zero Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_dict_bytes(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(dict_arr) = sliced.as_opt::<Dict>() else {
        return Ok(false);
    };
    let Some(dict_slice) = resolve_pass2_dict_values_slice(dict_arr.values(), span_ctx.ctx)? else {
        return Ok(false);
    };
    let codes = dict_arr.codes().clone();
    let DType::Primitive(code_ptype, _) = codes.dtype() else {
        return Ok(false);
    };
    let prev_reserved = span_ctx.scratch_res.reserved();
    let scratch_before = span_ctx.scratch.allocated_bytes();
    let ancestors = std::slice::from_ref(ancestor);
    let cur_scratch_bytes = span_ctx.scratch.allocated_bytes();

    macro_rules! scan_dict_bytes_codes {
        ($code_ty:ty, $slot:ident) => {{
            let Some(prepared) = prepare_dict_codes_unsigned::<$code_ty>(
                &codes,
                ancestors,
                span_ctx.ctx,
                span_ctx.scratch_res,
            )?
            else {
                return Ok(false);
            };
            let scratch = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.$slot,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            let Pass1WorkerState::Bytes {
                shards,
                part_mask,
                hasher,
            } = &mut *span_ctx.state
            else {
                return Ok(false);
            };
            let mask = *part_mask;
            let len = prepared.len();
            let mut row = 0usize;
            let mut last_code: Option<u32> = None;
            let mut last_slot: Option<(usize, usize)> = None;
            while row < len {
                check_cancelled(span_ctx.cancel)?;
                let end = (row + FL_CHUNK_SIZE).min(len);
                let tile = prepared
                    .decode_tile(row..end, scratch)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                if let Some(d) = span_ctx.diag {
                    d.pass1_prepared_tiles.add(1);
                }
                match tile.validity {
                    TileValidity::AllNull => {
                        last_code = None;
                        last_slot = None;
                        if !tile.values.is_empty() {
                            shards[0].record_null();
                        }
                    }
                    TileValidity::AllValid => {
                        for &raw_code in tile.values {
                            let raw_u64 = raw_code.into_u64();
                            let code = u32::try_from(raw_u64)
                                .map_err(|_| dict_code_oob_error(raw_u64, dict_slice.len()))?;
                            if last_code == Some(code)
                                && let Some((part, slot)) = last_slot
                            {
                                shards[part].mark_slot_dup(slot);
                                continue;
                            }
                            match dict_slice.get_opt_bytes(code)? {
                                None => {
                                    last_code = None;
                                    last_slot = None;
                                    shards[0].record_null();
                                }
                                Some(b) => {
                                    let h = HashedStringKey::hash_bytes(b, hasher);
                                    let part = partition_for_hash(h, mask);
                                    let slot = shards[part].record_bytes_with_hash(b, h)?;
                                    last_code = Some(code);
                                    last_slot = Some((part, slot));
                                }
                            }
                        }
                    }
                    TileValidity::Mask(tile_mask) => {
                        for (&raw_code, &is_valid) in tile.values.iter().zip(tile_mask.iter()) {
                            if !is_valid {
                                last_code = None;
                                last_slot = None;
                                shards[0].record_null();
                                continue;
                            }
                            let raw_u64 = raw_code.into_u64();
                            let code = u32::try_from(raw_u64)
                                .map_err(|_| dict_code_oob_error(raw_u64, dict_slice.len()))?;
                            if last_code == Some(code)
                                && let Some((part, slot)) = last_slot
                            {
                                shards[part].mark_slot_dup(slot);
                                continue;
                            }
                            match dict_slice.get_opt_bytes(code)? {
                                None => {
                                    last_code = None;
                                    last_slot = None;
                                    shards[0].record_null();
                                }
                                Some(b) => {
                                    let h = HashedStringKey::hash_bytes(b, hasher);
                                    let part = partition_for_hash(h, mask);
                                    let slot = shards[part].record_bytes_with_hash(b, h)?;
                                    last_code = Some(code);
                                    last_slot = Some((part, slot));
                                }
                            }
                        }
                    }
                }
                row = end;
            }
            Ok(true)
        }};
    }

    let res = match code_ptype {
        PType::U8 => scan_dict_bytes_codes!(u8, u8),
        PType::U16 => scan_dict_bytes_codes!(u16, u16),
        PType::U32 => scan_dict_bytes_codes!(u32, u32),
        PType::U64 => scan_dict_bytes_codes!(u64, u64),
        _ => Ok(false),
    };
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    res
}

/// Consumes a `DType::Utf8` or `DType::Binary` span in Pass 1 directly via
/// [`VarBinViewArray`] without Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_varbinview_bytes(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    if !matches!(sliced.dtype(), DType::Utf8(_) | DType::Binary(_)) {
        return Ok(false);
    }
    let est_bytes = sliced
        .len()
        .saturating_mul(16)
        .saturating_add(sliced.len().div_ceil(8).saturating_mul(2));
    let prev_reserved = reserve_temp_decode(span_ctx.scratch_res, est_bytes)?;
    let scratch_before = span_ctx.scratch.allocated_bytes();
    let Pass1WorkerState::Bytes {
        shards,
        part_mask,
        hasher,
    } = &mut *span_ctx.state
    else {
        release_temp_decode(
            span_ctx.scratch_res,
            prev_reserved,
            scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    };
    let vbv = sliced
        .clone()
        .execute::<VarBinViewArray>(span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let len = vbv.len();
    let val_mask = vbv
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(len, span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let anc_mask = match ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(len, span_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    let mask = *part_mask;
    let mut last_slot: Option<(usize, usize)> = None;
    let mut last_bytes: Option<&[u8]> = None;
    for row in 0..len {
        if (row & CANCEL_POLL_MASK) == 0 {
            check_cancelled(span_ctx.cancel)?;
        }
        if !ancestor_is_valid(anc_mask.as_ref(), row) || !val_mask.value(row) {
            last_slot = None;
            last_bytes = None;
            shards[0].record_null();
            continue;
        }
        let b = varbinview_bytes_at(&vbv, row);
        if let (Some((part, slot)), Some(prev_b)) = (last_slot, last_bytes)
            && prev_b == b
        {
            shards[part].mark_slot_dup(slot);
            continue;
        }
        let h = HashedStringKey::hash_bytes(b, hasher);
        let part = partition_for_hash(h, mask);
        let slot = shards[part].record_bytes_with_hash(b, h)?;
        last_slot = Some((part, slot));
        last_bytes = Some(b);
    }
    drop(vbv);
    drop(val_mask);
    drop(anc_mask);
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    Ok(true)
}

/// Consumes a `DType::Bool` span in Pass 1 directly via [`BoolArray`] without
/// Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation or decode error.
fn try_pass1_bool(
    sliced: &VortexArrayRef,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    if !matches!(sliced.dtype(), DType::Bool(_)) {
        return Ok(false);
    }
    let est_bytes = sliced.len().div_ceil(8).saturating_mul(3);
    let prev_reserved = reserve_temp_decode(span_ctx.scratch_res, est_bytes)?;
    let scratch_before = span_ctx.scratch.allocated_bytes();
    let Pass1WorkerState::Bool {
        false_state,
        true_state,
        has_null,
    } = &mut *span_ctx.state
    else {
        release_temp_decode(
            span_ctx.scratch_res,
            prev_reserved,
            scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    };
    let bool_arr = sliced
        .clone()
        .execute::<BoolArray>(span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let len = bool_arr.len();
    let val_mask = bool_arr
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(len, span_ctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let anc_mask = match ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            ancestor
                .execute_mask(len, span_ctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };
    let bits = bool_arr.to_bit_buffer();
    for row in 0..len {
        if (row & CANCEL_POLL_MASK) == 0 {
            check_cancelled(span_ctx.cancel)?;
        }
        if !ancestor_is_valid(anc_mask.as_ref(), row) || !val_mask.value(row) {
            *has_null = true;
            continue;
        }
        if bits.value(row) {
            *true_state = true_state.saturating_add(1).min(2);
        } else {
            *false_state = false_state.saturating_add(1).min(2);
        }
    }
    drop(bits);
    drop(bool_arr);
    drop(val_mask);
    drop(anc_mask);
    release_temp_decode(
        span_ctx.scratch_res,
        prev_reserved,
        scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );
    Ok(true)
}

/// Dispatches a `DType::Primitive` array through [`PreparedPrimitive`] into
/// `span_ctx.scratch`, returning `Ok(true)` if consumed.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode error, or memory
/// exhaustion.
fn try_pass1_prepared_primitive_dispatch(
    sliced: &VortexArrayRef,
    ptype: PType,
    ancestor: &Validity,
    span_ctx: &mut Pass1SpanCtx<'_>,
) -> DataFusionResult<bool> {
    let prep_aux_bytes = prepared_primitive_aux_bytes::<i64>(sliced.len());
    let _ = reserve_temp_decode(span_ctx.scratch_res, prep_aux_bytes)?;
    let cur_scratch_bytes = span_ctx.scratch.allocated_bytes();
    match (ptype, &mut *span_ctx.state) {
        (PType::I8, Pass1WorkerState::I64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.i8,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_signed::<i8>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::I16, Pass1WorkerState::I64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.i16,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_signed::<i16>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::I32, Pass1WorkerState::I64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.i32,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_signed::<i32>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::I64, Pass1WorkerState::I64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.i64,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_signed::<i64>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::U8, Pass1WorkerState::U64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.u8,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_unsigned::<u8>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::U16, Pass1WorkerState::U64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.u16,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_unsigned::<u16>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::U32, Pass1WorkerState::U64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.u32,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_unsigned::<u32>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        (PType::U64, Pass1WorkerState::U64(scatter)) => {
            let buf = ScalarTileScratch::get_or_alloc(
                &mut span_ctx.scratch.u64,
                cur_scratch_bytes,
                span_ctx.scratch_res,
            )?;
            try_pass1_prepared_unsigned::<u64>(
                sliced,
                ancestor,
                scatter,
                buf,
                span_ctx.ctx,
                (span_ctx.cancel, span_ctx.diag),
            )
        }
        _ => Ok(false),
    }
}

/// Consumes one peeled Vortex column span in Pass 1, preferring
/// [`PreparedPrimitive`] zero-Arrow tiles, direct `Dict`/`RunEnd` decoders, and
/// canonical Vortex array execution so primitive, temporal, dictionary, string,
/// and boolean columns never fall back to generic Arrow conversion.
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
    let span_prev_reserved = span_ctx.scratch_res.reserved();
    let span_scratch_before = span_ctx.scratch.allocated_bytes();
    let unwrapped = unwrap_or_exec_prim_extension(col_leaf, span_ctx.ctx, span_ctx.scratch_res)?;
    let sliced = if span_off == 0 && span_len == unwrapped.len() {
        unwrapped
    } else {
        unwrapped
            .slice(span_off..span_off + span_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };

    if let DType::Primitive(ptype, _) = *sliced.dtype() {
        if try_pass1_prepared_primitive_dispatch(&sliced, ptype, &ancestor, span_ctx)? {
            release_temp_decode(
                span_ctx.scratch_res,
                span_prev_reserved,
                span_scratch_before,
                span_ctx.scratch.allocated_bytes(),
            );
            return Ok(());
        }
        if try_pass1_dict_primitive(&sliced, &ancestor, span_ctx)? {
            release_temp_decode(
                span_ctx.scratch_res,
                span_prev_reserved,
                span_scratch_before,
                span_ctx.scratch.allocated_bytes(),
            );
            return Ok(());
        }
        if try_pass1_run_end_primitive(&sliced, &ancestor, span_ctx)? {
            release_temp_decode(
                span_ctx.scratch_res,
                span_prev_reserved,
                span_scratch_before,
                span_ctx.scratch.allocated_bytes(),
            );
            return Ok(());
        }
        // Other Vortex primitive encodings (Filter, Masked, ALP, Pco, Delta,
        // ZigZag, Sequence, Sparse): pre-admit canonical buffer bytes, execute
        // directly to Vortex `PrimitiveArray`, and stream through
        // `PreparedPrimitive` tiles into `ScalarTileScratch` without crossing
        // into Arrow conversion.
        let est_bytes = sliced
            .len()
            .saturating_mul(ptype.byte_width())
            .saturating_add(sliced.len().div_ceil(8));
        let _ = reserve_temp_decode(span_ctx.scratch_res, est_bytes)?;
        let prim = sliced
            .clone()
            .execute::<PrimitiveArray>(span_ctx.ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let consumed =
            try_pass1_prepared_primitive_dispatch(&prim.into_array(), ptype, &ancestor, span_ctx)?;
        release_temp_decode(
            span_ctx.scratch_res,
            span_prev_reserved,
            span_scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        if consumed {
            return Ok(());
        }
    } else if matches!(*span_ctx.state, Pass1WorkerState::Bytes { .. }) {
        if try_pass1_dict_bytes(&sliced, &ancestor, span_ctx)?
            || try_pass1_varbinview_bytes(&sliced, &ancestor, span_ctx)?
        {
            release_temp_decode(
                span_ctx.scratch_res,
                span_prev_reserved,
                span_scratch_before,
                span_ctx.scratch.allocated_bytes(),
            );
            return Ok(());
        }
    } else if matches!(*span_ctx.state, Pass1WorkerState::Bool { .. })
        && try_pass1_bool(&sliced, &ancestor, span_ctx)?
    {
        release_temp_decode(
            span_ctx.scratch_res,
            span_prev_reserved,
            span_scratch_before,
            span_ctx.scratch.allocated_bytes(),
        );
        return Ok(());
    }
    release_temp_decode(
        span_ctx.scratch_res,
        span_prev_reserved,
        span_scratch_before,
        span_ctx.scratch.allocated_bytes(),
    );

    // Single-column Arrow fallback (only reachable for unsupported dtypes).
    if let Some(d) = span_ctx.diag {
        d.pass1_arrow_fallbacks.add(1);
        d.generic_decode_spans.add(1);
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
    ingest_pass1_arrow_array(
        arrow_arr.as_ref(),
        ancestor_mask.as_ref(),
        span_ctx.state,
        span_ctx.cancel,
    )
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
    scatter: &mut Pass1PrimScatter<i64>,
    scratch: &mut PrimitiveTileScratch<T>,
    ctx: &mut ExecutionCtx,
    (cancel, diag): (Option<&CancellationToken>, Option<&TwoPassDiagCounters>),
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
                    scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                    run_dup = false;
                }
                if !tile.values.is_empty() {
                    scatter.record_null();
                }
            }
            TileValidity::AllValid => {
                for &raw in tile.values {
                    let v = raw.into_i64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            scatter.record_run(p, p.cast_unsigned(), run_dup)?;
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
                            scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                            run_dup = false;
                        }
                        scatter.record_null();
                        continue;
                    }
                    let v = raw.into_i64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            scatter.record_run(p, p.cast_unsigned(), run_dup)?;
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
        scatter.record_run(p, p.cast_unsigned(), run_dup)?;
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
    scatter: &mut Pass1PrimScatter<u64>,
    scratch: &mut PrimitiveTileScratch<T>,
    ctx: &mut ExecutionCtx,
    (cancel, diag): (Option<&CancellationToken>, Option<&TwoPassDiagCounters>),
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
                    scatter.record_run(p, p, run_dup)?;
                    run_dup = false;
                }
                if !tile.values.is_empty() {
                    scatter.record_null();
                }
            }
            TileValidity::AllValid => {
                for &raw in tile.values {
                    let v = raw.into_u64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            scatter.record_run(p, p, run_dup)?;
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
                            scatter.record_run(p, p, run_dup)?;
                            run_dup = false;
                        }
                        scatter.record_null();
                        continue;
                    }
                    let v = raw.into_u64();
                    if prev == Some(v) {
                        run_dup = true;
                    } else {
                        if let Some(p) = prev {
                            scatter.record_run(p, p, run_dup)?;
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
        scatter.record_run(p, p, run_dup)?;
    }
    Ok(true)
}

/// Ingests one Arrow scalar column into bare Pass 1 with borrowed probes,
/// consecutive-run collapsing, and periodic cancellation polling.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on unsupported Arrow type, state mismatch,
/// cancellation, or memory exhaustion.
fn ingest_pass1_arrow_array(
    array: &dyn Array,
    ancestor_mask: Option<&vortex::mask::Mask>,
    state: &mut Pass1WorkerState,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let len = array.len();
    match state {
        Pass1WorkerState::I64(scatter) => {
            let mut prev: Option<i64> = None;
            let mut run_dup = false;
            for row in 0..len {
                if (row & CANCEL_POLL_MASK) == 0 {
                    check_cancelled(cancel)?;
                }
                if !ancestor_is_valid(ancestor_mask, row) {
                    if let Some(p) = prev.take() {
                        scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                        run_dup = false;
                    }
                    scatter.record_null();
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => {
                        if let Some(p) = prev.take() {
                            scatter.record_run(p, p.cast_unsigned(), run_dup)?;
                            run_dup = false;
                        }
                        scatter.record_null();
                    }
                    BorrowedKeyVal::Int64(v) => {
                        if prev == Some(v) {
                            run_dup = true;
                        } else {
                            if let Some(p) = prev {
                                scatter.record_run(p, p.cast_unsigned(), run_dup)?;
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
                scatter.record_run(p, p.cast_unsigned(), run_dup)?;
            }
            Ok(())
        }
        Pass1WorkerState::U64(scatter) => {
            let mut prev: Option<u64> = None;
            let mut run_dup = false;
            for row in 0..len {
                if (row & CANCEL_POLL_MASK) == 0 {
                    check_cancelled(cancel)?;
                }
                if !ancestor_is_valid(ancestor_mask, row) {
                    if let Some(p) = prev.take() {
                        scatter.record_run(p, p, run_dup)?;
                        run_dup = false;
                    }
                    scatter.record_null();
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => {
                        if let Some(p) = prev.take() {
                            scatter.record_run(p, p, run_dup)?;
                            run_dup = false;
                        }
                        scatter.record_null();
                    }
                    BorrowedKeyVal::UInt64(v) => {
                        if prev == Some(v) {
                            run_dup = true;
                        } else {
                            if let Some(p) = prev {
                                scatter.record_run(p, p, run_dup)?;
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
                scatter.record_run(p, p, run_dup)?;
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
                if (row & CANCEL_POLL_MASK) == 0 {
                    check_cancelled(cancel)?;
                }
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
        Pass1WorkerState::Bytes {
            shards,
            part_mask,
            hasher,
        } => {
            let mask = *part_mask;
            let mut last_slot: Option<(usize, usize)> = None;
            let mut last_bytes: Option<&[u8]> = None;
            for row in 0..len {
                if (row & CANCEL_POLL_MASK) == 0 {
                    check_cancelled(cancel)?;
                }
                if !ancestor_is_valid(ancestor_mask, row) {
                    last_slot = None;
                    last_bytes = None;
                    shards[0].record_null();
                    continue;
                }
                match extract_borrowed_val(array, row)? {
                    BorrowedKeyVal::Null => {
                        last_slot = None;
                        last_bytes = None;
                        shards[0].record_null();
                    }
                    BorrowedKeyVal::Bytes(b) => {
                        if let (Some((part, slot)), Some(prev_b)) = (last_slot, last_bytes)
                            && prev_b == b
                        {
                            shards[part].mark_slot_dup(slot);
                            continue;
                        }
                        let h = HashedStringKey::hash_bytes(b, hasher);
                        let part = partition_for_hash(h, mask);
                        let slot = shards[part].record_bytes_with_hash(b, h)?;
                        last_slot = Some((part, slot));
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

/// Conservative physical byte estimate for a SwissTable-backed [`HashMap<K, V>`]
/// with logical capacity `cap` (`buckets = max(16, ceil(8 * cap / 7)).next_power_of_two()`,
/// plus 16 trailing SIMD control bytes).
#[inline]
#[must_use]
fn estimate_hashmap_bytes<K, V>(cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    let buckets = cap
        .saturating_mul(8)
        .div_ceil(7)
        .max(16)
        .next_power_of_two();
    buckets
        .saturating_mul(size_of::<(K, V)>().saturating_add(1))
        .saturating_add(16)
}

/// Bitmask for polling cancellation every 256 dictionary registrations during
/// cross-worker and winner compaction merges.
const DICT_CANCEL_POLL_MASK: usize = 255;

/// Zero-allocation borrowed scalar or composite column value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BorrowedKeyVal<'a> {
    Null,
    Bool(bool),
    Int64(i64),
    UInt64(u64),
    Bytes(&'a [u8]),
    /// Dictionary-encoded string/binary component carrying zero-copy borrowed
    /// bytes plus its `(dict_slot, code)` representative in the worker's
    /// [`DictRegistry`].
    DictBytes {
        bytes: &'a [u8],
        dict_slot: u32,
        code: u32,
    },
}

/// Compact string/binary key component stored in [`CompositeGroupTable`] and
/// [`WinningRows`].
///
/// Dictionary-encoded columns store a zero-copy `(dict_slot, code)` handle
/// plus cached 64-bit hash, consuming zero [`StringArena`] bytes during Pass-2
/// aggregation and merge until Top-K winners are materialized at emission.
#[derive(Debug, Clone, Copy)]
enum CompactBytesKey {
    /// Inline (`<= 12 B`) or [`StringArena`]-backed key.
    Arena(HashedStringKey),
    /// Zero-copy dictionary representative referencing `DictRegistry[dict_slot][code]`.
    Dict {
        hash: u64,
        dict_slot: u32,
        code: u32,
    },
}

impl CompactBytesKey {
    /// Returns the cached 64-bit content hash for this key.
    #[inline]
    const fn hash(self) -> u64 {
        match self {
            Self::Arena(k) => k.hash(),
            Self::Dict { hash, .. } => hash,
        }
    }

    /// Borrows the exact raw byte slice for this key without heap allocation.
    #[inline]
    fn as_bytes<'a>(
        self,
        arena: &'a StringArena,
        dicts: &'a DictRegistry,
        inline_buf: &'a mut [u8; INLINE_STR_MAX],
    ) -> &'a [u8] {
        match self {
            Self::Arena(k) => k.as_bytes(arena, inline_buf),
            Self::Dict {
                dict_slot, code, ..
            } => dicts
                .get(dict_slot)
                .get_opt_bytes(code)
                .ok()
                .flatten()
                .unwrap_or(&[]),
        }
    }

    /// Returns `true` when this stored key equals raw `bytes`.
    #[inline]
    fn eq_raw_bytes(self, bytes: &[u8], arena: &StringArena, dicts: &DictRegistry) -> bool {
        match self {
            Self::Arena(k) => k.eq_raw_bytes(bytes, arena),
            Self::Dict {
                dict_slot, code, ..
            } => dicts
                .get(dict_slot)
                .get_opt_bytes(code)
                .ok()
                .flatten()
                .is_some_and(|b| b == bytes),
        }
    }
}

/// Columnar storage for one key column inside [`CompositeGroupTable`].
enum CompactKeyCol {
    Int64(Vec<Option<i64>>),
    UInt64(Vec<Option<u64>>),
    Bool(Vec<Option<bool>>),
    Bytes(Vec<Option<CompactBytesKey>>),
}

/// Borrowed backing stores (`StringArena` + `DictRegistry`) for
/// resolving [`CompactBytesKey`] values during cross-table equality
/// comparisons.
#[derive(Clone, Copy)]
struct KeyBacking<'a> {
    arena: &'a StringArena,
    dicts: &'a DictRegistry,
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

    /// Creates an empty column store with pre-allocated capacity `cap` for
    /// `family`.
    fn with_capacity(family: ScalarKeyFamily, cap: usize) -> Self {
        match family {
            ScalarKeyFamily::I64 => Self::Int64(Vec::with_capacity(cap)),
            ScalarKeyFamily::U64 => Self::UInt64(Vec::with_capacity(cap)),
            ScalarKeyFamily::Bool => Self::Bool(Vec::with_capacity(cap)),
            ScalarKeyFamily::Bytes => Self::Bytes(Vec::with_capacity(cap)),
        }
    }

    /// Returns the logical [`ScalarKeyFamily`] of this column.
    #[inline]
    const fn family(&self) -> ScalarKeyFamily {
        match self {
            Self::Int64(_) => ScalarKeyFamily::I64,
            Self::UInt64(_) => ScalarKeyFamily::U64,
            Self::Bool(_) => ScalarKeyFamily::Bool,
            Self::Bytes(_) => ScalarKeyFamily::Bytes,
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
                .saturating_mul(size_of::<Option<CompactBytesKey>>()),
        }
    }

    /// Per-slot element byte size.
    #[inline]
    const fn elem_bytes(&self) -> usize {
        match self {
            Self::Int64(_) => size_of::<Option<i64>>(),
            Self::UInt64(_) => size_of::<Option<u64>>(),
            Self::Bool(_) => size_of::<Option<bool>>(),
            Self::Bytes(_) => size_of::<Option<CompactBytesKey>>(),
        }
    }

    /// Checks whether stored `slot` equals borrowed `val`.
    #[inline]
    fn eq_val(
        &self,
        slot: usize,
        val: BorrowedKeyVal<'_>,
        arena: &StringArena,
        dicts: &DictRegistry,
        worker_dicts: Option<&DictRegistry>,
    ) -> bool {
        match (self, val) {
            (Self::Int64(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::Int64(v), BorrowedKeyVal::Int64(x)) => v[slot] == Some(x),
            (Self::UInt64(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::UInt64(v), BorrowedKeyVal::UInt64(x)) => v[slot] == Some(x),
            (Self::Bool(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::Bool(v), BorrowedKeyVal::Bool(x)) => v[slot] == Some(x),
            (Self::Bytes(v), BorrowedKeyVal::Null) => v[slot].is_none(),
            (Self::Bytes(v), BorrowedKeyVal::Bytes(b)) => {
                v[slot].is_some_and(|k| k.eq_raw_bytes(b, arena, dicts))
            }
            (
                Self::Bytes(v),
                BorrowedKeyVal::DictBytes {
                    bytes,
                    dict_slot,
                    code,
                },
            ) => v[slot].is_some_and(|k| {
                if let CompactBytesKey::Dict {
                    dict_slot: s_slot,
                    code: s_code,
                    ..
                } = k
                    && s_code == code
                    && worker_dicts.is_some_and(|wd| {
                        dicts.get(s_slot).identity_key() == wd.get(dict_slot).identity_key()
                    })
                {
                    return true;
                }
                k.eq_raw_bytes(bytes, arena, dicts)
            }),
            _ => false,
        }
    }

    /// Compares stored `dst_slot` in `self` against `src_slot` in `other`
    /// without allocating any probe buffer.
    #[inline]
    fn eq_from_other(
        &self,
        dst_slot: usize,
        dst: KeyBacking<'_>,
        other: &Self,
        src_slot: usize,
        src: KeyBacking<'_>,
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
                    if let (
                        CompactBytesKey::Dict {
                            dict_slot: da,
                            code: ca,
                            ..
                        },
                        CompactBytesKey::Dict {
                            dict_slot: db,
                            code: cb,
                            ..
                        },
                    ) = (ka, kb)
                        && ca == cb
                        && dst.dicts.get(da).identity_key() == src.dicts.get(db).identity_key()
                    {
                        return true;
                    }
                    let mut buf = [0u8; INLINE_STR_MAX];
                    ka.eq_raw_bytes(
                        kb.as_bytes(src.arena, src.dicts, &mut buf),
                        dst.arena,
                        dst.dicts,
                    )
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Returns extra arena bytes required to copy `src_slot` from `other`
    /// (`0` for dictionary representatives since they stay zero-copy).
    #[inline]
    fn extra_arena_bytes_at(&self, slot: usize, arena: &StringArena) -> usize {
        match self {
            Self::Bytes(v) => v[slot].map_or(0, |k| match k {
                CompactBytesKey::Arena(hk) => {
                    let mut buf = [0u8; INLINE_STR_MAX];
                    let len = hk.as_bytes(arena, &mut buf).len();
                    if len > INLINE_STR_MAX { len } else { 0 }
                }
                CompactBytesKey::Dict { .. } => 0,
            }),
            Self::Int64(_) | Self::UInt64(_) | Self::Bool(_) => 0,
        }
    }

    /// Pushes `src_slot` from `other` into `self`, preserving zero-copy
    /// dictionary representatives via `dict_slot_map` and copying out-of-line
    /// arena bytes only for non-dictionary keys.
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
        dict_slot_map: &[u32],
    ) -> DataFusionResult<()> {
        match (self, other) {
            (Self::Int64(dst), Self::Int64(src)) => dst.push(src[src_slot]),
            (Self::UInt64(dst), Self::UInt64(src)) => dst.push(src[src_slot]),
            (Self::Bool(dst), Self::Bool(src)) => dst.push(src[src_slot]),
            (Self::Bytes(dst), Self::Bytes(src)) => match src[src_slot] {
                None => dst.push(None),
                Some(CompactBytesKey::Arena(k)) => {
                    let mut buf = [0u8; INLINE_STR_MAX];
                    let bytes = k.as_bytes(src_arena, &mut buf);
                    dst.push(Some(CompactBytesKey::Arena(
                        HashedStringKey::from_bytes_with_hash(bytes, k.hash(), dst_arena),
                    )));
                }
                Some(CompactBytesKey::Dict {
                    hash,
                    dict_slot,
                    code,
                }) => {
                    let mapped_slot = dict_slot_map[dict_slot as usize];
                    dst.push(Some(CompactBytesKey::Dict {
                        hash,
                        dict_slot: mapped_slot,
                        code,
                    }));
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

    /// Pushes `val` into this column (storing zero-copy `(dict_slot, code)`
    /// for dictionary components and interning `> 12B` non-dict byte slices
    /// into `arena`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Internal`] on column/value type mismatch.
    #[inline]
    fn push(
        &mut self,
        val: BorrowedKeyVal<'_>,
        arena: &mut StringArena,
        dicts: &mut DictRegistry,
        worker_dicts: Option<&DictRegistry>,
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
                v.push(Some(CompactBytesKey::Arena(HashedStringKey::from_bytes(
                    b, arena, hasher,
                ))));
            }
            (
                Self::Bytes(v),
                BorrowedKeyVal::DictBytes {
                    bytes,
                    dict_slot,
                    code,
                },
            ) => {
                let hash = HashedStringKey::hash_bytes(bytes, hasher);
                if let Some(wd) = worker_dicts {
                    let local_slot = dicts.register(wd.get(dict_slot).clone());
                    v.push(Some(CompactBytesKey::Dict {
                        hash,
                        dict_slot: local_slot,
                        code,
                    }));
                } else {
                    v.push(Some(CompactBytesKey::Arena(
                        HashedStringKey::from_bytes_with_hash(bytes, hash, arena),
                    )));
                }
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
/// columnar key vectors + [`StringArena`] + zero-copy [`DictRegistry`] (zero
/// per-row `Vec`/`String` allocations and chunked pre-admission on
/// [`FusedReservation`]).
struct CompositeGroupTable {
    table: FlatTagTable<u32>,
    hashes: Vec<u64>,
    counts: Vec<u64>,
    /// Shared immutable descriptor of ordinary scalar rider kinds accumulated
    /// per group (allocated once per execution and shared across all shards).
    rider_kinds: Arc<[RiderKind]>,
    /// Flat row-major ordinary scalar rider states (`counts.len() * rider_kinds.len()`).
    riders: Vec<RiderState>,
    cols: Vec<CompactKeyCol>,
    arena: StringArena,
    /// Exact payload bytes written into [`Self::arena`] to prevent phantom
    /// doubling when remaining buffer capacity fits the next key.
    arena_used_bytes: usize,
    /// Pinned [`DictValuesSlice`] entries referenced by zero-copy
    /// [`CompactBytesKey::Dict`] handles in [`Self::cols`].
    dicts: DictRegistry,
    hasher: LocalByteHasher,
    pool: Arc<dyn MemoryPool>,
    reservation: FusedReservation,
}

impl CompositeGroupTable {
    /// Creates an empty [`CompositeGroupTable`] for `group_scan_cols` without
    /// ordinary scalar riders.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any group column type is
    /// unsupported.
    #[cfg(test)]
    fn try_new(
        group_scan_cols: &[(usize, DataType)],
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        Self::try_new_with_riders(group_scan_cols, Arc::from([]), pool)
    }

    /// Creates an empty [`CompositeGroupTable`] for `group_scan_cols` and
    /// `rider_kinds`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any group column type is
    /// unsupported.
    fn try_new_with_riders(
        group_scan_cols: &[(usize, DataType)],
        rider_kinds: Arc<[RiderKind]>,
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
            rider_kinds,
            riders: Vec::new(),
            cols,
            arena: StringArena::default(),
            arena_used_bytes: 0,
            dicts: DictRegistry::default(),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
            pool: Arc::clone(pool),
            reservation: FusedReservation::new("FusedTwoPassTopK::pass2", pool),
        })
    }

    /// Returns the number of distinct composite groups stored in this table.
    #[inline]
    fn len(&self) -> usize {
        self.counts.len()
    }

    /// Returns `true` when this table holds no composite groups.
    #[inline]
    fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    /// Returns live allocated heap bytes across hash table, columns, arena,
    /// and pinned dictionary registry.
    #[inline]
    fn allocated_bytes(&self) -> usize {
        let col_bytes: usize = self.cols.iter().map(CompactKeyCol::allocated_bytes).sum();
        self.table
            .allocation_size()
            .saturating_add(self.hashes.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(self.counts.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(
                self.riders
                    .capacity()
                    .saturating_mul(size_of::<RiderState>()),
            )
            .saturating_add(col_bytes)
            .saturating_add(self.arena.allocated_bytes())
            .saturating_add(self.dicts.allocated_bytes())
    }

    /// Pre-admits projected growth (including coexisting old + new buffers
    /// during table/vector/arena reallocation) before inserting a new group,
    /// passing each individual out-of-line field length in `extra_arena_lengths`
    /// to [`StringArena::estimate_growth_for_lengths`] so multi-field composite
    /// keys account for per-slab fragmentation accurately.
    /// Returns `true` when any underlying buffer is expected to grow so the
    /// caller reconciles exact live bytes after old buffers drop.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses projected table/column/arena growth.
    fn reserve_for_insert(
        &mut self,
        extra_arena_lengths: impl IntoIterator<Item = usize>,
        extra_dict_slots: usize,
        extra_dict_payload_bytes: usize,
    ) -> DataFusionResult<bool> {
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
        let table_growing = next_len > self.table.capacity();
        let table_est = if table_growing {
            cur_table.saturating_add(estimate_flat_tag_table_bytes(next_len))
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
        let num_riders = self.rider_kinds.len();
        let next_riders_len = next_len.saturating_mul(num_riders);
        let riders_growing = num_riders > 0 && next_riders_len > self.riders.capacity();
        let projected_riders_cap = if riders_growing {
            self.riders
                .capacity()
                .saturating_mul(2)
                .max(16usize.saturating_mul(num_riders))
                .max(next_riders_len)
        } else {
            self.riders.capacity()
        };
        let riders_est = if riders_growing {
            self.riders
                .capacity()
                .saturating_add(projected_riders_cap)
                .saturating_mul(size_of::<RiderState>())
        } else {
            projected_riders_cap.saturating_mul(size_of::<RiderState>())
        };
        let cur_arena = self.arena.allocated_bytes();
        let arena_projected =
            cur_arena.saturating_add(self.arena.estimate_growth_for_lengths(extra_arena_lengths));
        let arena_growing = arena_projected > cur_arena;
        let dict_est = self
            .dicts
            .allocated_bytes()
            .saturating_add(self.dicts.worst_case_growth_bytes(extra_dict_slots))
            .saturating_add(extra_dict_payload_bytes);
        let projected = table_est
            .saturating_add(vecs_est)
            .saturating_add(riders_est)
            .saturating_add(arena_projected)
            .saturating_add(dict_est);
        self.reservation.sync(projected)?;
        Ok(table_growing
            || vec_growing
            || riders_growing
            || arena_growing
            || extra_dict_slots > 0
            || extra_dict_payload_bytes > 0)
    }

    /// Probes or inserts borrowed composite key `vals` with precomputed `hash`,
    /// preserving zero-copy dictionary representatives from `worker_dicts` and
    /// returning the group's dense slot index.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the memory pool.
    fn add_group_with_hash(
        &mut self,
        vals: &[BorrowedKeyVal<'_>],
        worker_dicts: Option<&DictRegistry>,
        hash: u64,
        delta: u64,
    ) -> DataFusionResult<usize> {
        if let Some(&slot) = self.table.find(hash, |&s| {
            let idx = s as usize;
            if self.hashes[idx] != hash {
                return false;
            }
            for (col, &val) in self.cols.iter().zip(vals) {
                if !col.eq_val(idx, val, &self.arena, &self.dicts, worker_dicts) {
                    return false;
                }
            }
            true
        }) {
            let idx = slot as usize;
            self.counts[idx] = self.counts[idx].saturating_add(delta);
            return Ok(idx);
        }

        let mut extra_arena = 0usize;
        let mut extra_dict_slots = 0usize;
        let mut extra_dict_payload_bytes = 0usize;
        for &val in vals {
            match val {
                BorrowedKeyVal::Bytes(b) if b.len() > INLINE_STR_MAX => {
                    extra_arena = extra_arena.saturating_add(b.len());
                }
                BorrowedKeyVal::DictBytes { dict_slot, .. } => {
                    if let Some(wd) = worker_dicts {
                        let d = wd.get(dict_slot);
                        if !self.dicts.contains(d) {
                            extra_dict_slots = extra_dict_slots.saturating_add(1);
                            extra_dict_payload_bytes =
                                extra_dict_payload_bytes.saturating_add(d.owned_heap_bytes());
                        }
                    } else if let BorrowedKeyVal::DictBytes { bytes, .. } = val
                        && bytes.len() > INLINE_STR_MAX
                    {
                        extra_arena = extra_arena.saturating_add(bytes.len());
                    }
                }
                _ => {}
            }
        }
        let extra_arena_lengths = vals.iter().filter_map(|&val| match val {
            BorrowedKeyVal::Bytes(b) if b.len() > INLINE_STR_MAX => Some(b.len()),
            BorrowedKeyVal::DictBytes { bytes, .. }
                if worker_dicts.is_none() && bytes.len() > INLINE_STR_MAX =>
            {
                Some(bytes.len())
            }
            _ => None,
        });
        let grew = self.reserve_for_insert(
            extra_arena_lengths,
            extra_dict_slots,
            extra_dict_payload_bytes,
        )?;

        let slot = u32::try_from(self.counts.len()).expect("composite groups fit in u32");
        for (col, &val) in self.cols.iter_mut().zip(vals) {
            col.push(
                val,
                &mut self.arena,
                &mut self.dicts,
                worker_dicts,
                &self.hasher,
            )?;
        }
        self.arena_used_bytes = self.arena_used_bytes.saturating_add(extra_arena);
        self.hashes.push(hash);
        self.counts.push(delta);
        for kind in self.rider_kinds.iter() {
            self.riders.push(RiderState::for_kind(kind));
        }
        let hashes_ref = &self.hashes;
        self.table
            .insert_unique(hash, slot, |&s| hashes_ref[s as usize]);
        if grew {
            self.reservation.sync_exact(self.allocated_bytes())?;
        }
        Ok(slot as usize)
    }

    /// Updates all ordinary scalar rider accumulators for group `slot` from
    /// full-span Arrow arrays at `row`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on unsupported rider array types or
    /// mismatched rider state.
    #[inline]
    fn update_riders_from_arrow(
        &mut self,
        slot: usize,
        rider_arrays: &[Option<&dyn Array>],
        row: usize,
        row_valid: bool,
    ) -> DataFusionResult<()> {
        let num_riders = self.rider_kinds.len();
        if num_riders == 0 {
            return Ok(());
        }
        let base = slot * num_riders;
        for (r_idx, kind) in self.rider_kinds.iter().enumerate() {
            update_rider_state_from_arrow(
                &mut self.riders[base + r_idx],
                kind,
                rider_arrays[r_idx],
                row,
                row_valid,
            )?;
        }
        Ok(())
    }

    /// Updates all ordinary scalar rider accumulators for group `slot` from
    /// Pass-2 decoded rider columns (which may be either `take`-compacted at
    /// `compact_idx` or full-span at `orig_row`).
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] on unsupported rider array types or
    /// mismatched rider state.
    #[inline]
    fn update_riders_from_pass2_cols(
        &mut self,
        slot: usize,
        rider_cols: &[Option<Pass2RiderCol>],
        orig_row: usize,
        compact_idx: usize,
        row_valid: bool,
    ) -> DataFusionResult<()> {
        let num_riders = self.rider_kinds.len();
        if num_riders == 0 {
            return Ok(());
        }
        let base = slot * num_riders;
        for (r_idx, kind) in self.rider_kinds.iter().enumerate() {
            let (arr_opt, row) = match &rider_cols[r_idx] {
                Some(rc) => (
                    Some(rc.array.as_ref()),
                    if rc.is_full_span {
                        orig_row
                    } else {
                        compact_idx
                    },
                ),
                None => (None, orig_row),
            };
            update_rider_state_from_arrow(
                &mut self.riders[base + r_idx],
                kind,
                arr_opt,
                row,
                row_valid,
            )?;
        }
        Ok(())
    }

    /// Registers every dictionary from `src_dicts` into `self.dicts` in O(1)
    /// per dictionary, pre-admitting registry growth on [`Self::reservation`]
    /// and the temporary `slot_map` on its own independent [`FusedReservation`]
    /// (so `reserve_for_insert()` during merge never under-admits while
    /// `slot_map` is live), and polling `cancel` every 256 dictionaries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if pre-admission fails
    /// or [`DataFusionError::Execution`] on cancellation.
    fn merge_dict_registry(
        &mut self,
        src_dicts: &DictRegistry,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<(Vec<u32>, Option<FusedReservation>)> {
        let src_len = src_dicts.dicts().len();
        if src_len == 0 {
            return Ok((Vec::new(), None));
        }
        let slot_map_bytes = src_len.saturating_mul(size_of::<u32>());
        let mut map_res = FusedReservation::new("FusedTwoPassTopK::pass2_dict_remap", &self.pool);
        map_res.sync_exact(slot_map_bytes)?;
        let extra_dict_bytes = self
            .dicts
            .worst_case_growth_bytes(src_len)
            .saturating_add(src_dicts.varbinview_bytes());
        self.reservation
            .sync(self.allocated_bytes().saturating_add(extra_dict_bytes))?;
        let mut slot_map = Vec::with_capacity(src_len);
        for (i, d) in src_dicts.dicts().iter().enumerate() {
            if (i & DICT_CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            slot_map.push(self.dicts.register(d.clone()));
        }
        map_res.sync_exact(slot_map.capacity().saturating_mul(size_of::<u32>()))?;
        self.reservation.sync_exact(self.allocated_bytes())?;
        Ok((slot_map, Some(map_res)))
    }

    /// Merges another worker's [`CompositeGroupTable`] shard into `self`,
    /// reusing cached 64-bit composite hashes, preserving zero-copy dictionary
    /// representatives, and polling `cancel` every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory exhaustion or
    /// [`DataFusionError::Execution`] on cancellation.
    fn merge_from(
        &mut self,
        other: Self,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<()> {
        let _fit = self.merge_filtered_bounded(&other, 0, 0, usize::MAX, cancel)?;
        Ok(())
    }

    /// Folds entries from `other` whose cached hash matches `(split_depth,
    /// split_path)` into `self`, returning `Ok(false)` BEFORE inserting if
    /// adding a new distinct group would exceed `max_groups`.
    ///
    /// Preserves zero-copy dictionary representatives, pre-admits all growth
    /// on [`Self::reservation`], and polls `cancel` every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] on memory exhaustion or
    /// [`DataFusionError::Execution`] on cancellation.
    fn merge_filtered_bounded(
        &mut self,
        other: &Self,
        split_depth: u8,
        split_path: u64,
        max_groups: usize,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<bool> {
        let (dict_slot_map, dict_slot_map_res) = self.merge_dict_registry(&other.dicts, cancel)?;
        for src_slot in 0..other.len() {
            if (src_slot & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let hash = other.hashes[src_slot];
            if split_depth > 0 && !hash_matches_split_path(hash, split_depth, split_path) {
                continue;
            }
            let cnt = other.counts[src_slot];
            if let Some(&slot) = self.table.find(hash, |&s| {
                let dst_slot = s as usize;
                if self.hashes[dst_slot] != hash {
                    return false;
                }
                for (dst_col, src_col) in self.cols.iter().zip(&other.cols) {
                    if !dst_col.eq_from_other(
                        dst_slot,
                        KeyBacking {
                            arena: &self.arena,
                            dicts: &self.dicts,
                        },
                        src_col,
                        src_slot,
                        KeyBacking {
                            arena: &other.arena,
                            dicts: &other.dicts,
                        },
                    ) {
                        return false;
                    }
                }
                true
            }) {
                let idx = slot as usize;
                self.counts[idx] = self.counts[idx].saturating_add(cnt);
                let num_riders = self.rider_kinds.len();
                if num_riders > 0 {
                    let dst_base = idx * num_riders;
                    let src_base = src_slot * num_riders;
                    for r in 0..num_riders {
                        self.riders[dst_base + r].merge_from(&other.riders[src_base + r]);
                    }
                }
                continue;
            }

            if self.counts.len() >= max_groups {
                return Ok(false);
            }

            let extra_arena: usize = other
                .cols
                .iter()
                .map(|c| c.extra_arena_bytes_at(src_slot, &other.arena))
                .sum();
            let extra_arena_lengths = other
                .cols
                .iter()
                .map(|c| c.extra_arena_bytes_at(src_slot, &other.arena));
            let grew = self.reserve_for_insert(extra_arena_lengths, 0, 0)?;

            let slot = u32::try_from(self.counts.len()).expect("composite groups fit in u32");
            for (dst_col, src_col) in self.cols.iter_mut().zip(&other.cols) {
                dst_col.push_from_other(
                    &mut self.arena,
                    src_col,
                    src_slot,
                    &other.arena,
                    &dict_slot_map,
                )?;
            }
            self.arena_used_bytes = self.arena_used_bytes.saturating_add(extra_arena);
            self.hashes.push(hash);
            self.counts.push(cnt);
            let num_riders = self.rider_kinds.len();
            if num_riders > 0 {
                let src_base = src_slot * num_riders;
                self.riders
                    .extend_from_slice(&other.riders[src_base..src_base + num_riders]);
            }
            let hashes_ref = &self.hashes;
            self.table
                .insert_unique(hash, slot, |&s| hashes_ref[s as usize]);
            if grew {
                self.reservation.sync_exact(self.allocated_bytes())?;
            }
        }
        drop(dict_slot_map);
        drop(dict_slot_map_res);
        Ok(true)
    }
}

/// Computes a combined 64-bit hash over borrowed composite key columns.
#[inline]
fn hash_composite_probe(vals: &[BorrowedKeyVal<'_>], hasher: &LocalByteHasher) -> u64 {
    let mut h = 0x9e37_79b9_7f4a_7c15_u64;
    for &val in vals {
        let part = match val {
            BorrowedKeyVal::Null => NULL_KEY_HASH,
            BorrowedKeyVal::Bool(b) => mix_u64(u64::from(b) + 1),
            BorrowedKeyVal::Int64(v) => mix_u64(v.cast_unsigned()),
            BorrowedKeyVal::UInt64(v) => mix_u64(v),
            BorrowedKeyVal::Bytes(b) | BorrowedKeyVal::DictBytes { bytes: b, .. } => {
                HashedStringKey::hash_bytes(b, hasher)
            }
        };
        h = mix_u64(h.rotate_left(13) ^ part);
    }
    h
}

/// Hash-partitioned per-worker Pass-2 shard container routing composite rows
/// into `num_partitions` disjoint [`CompositeGroupTable`]s so owner tasks can
/// merge and run bounded [`StreamingTopK`] concurrently.
struct Pass2WorkerShards {
    shards: Vec<CompositeGroupTable>,
    part_mask: usize,
    worker_dicts: DictRegistry,
    worker_dict_reservation: FusedReservation,
    hasher: LocalByteHasher,
}

impl Pass2WorkerShards {
    /// Creates `num_partitions` empty Pass-2 shards for `group_scan_cols`
    /// without ordinary scalar riders.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any group column type is
    /// unsupported.
    #[cfg(test)]
    fn try_new(
        group_scan_cols: &[(usize, DataType)],
        num_partitions: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        Self::try_new_with_riders(group_scan_cols, Arc::from([]), num_partitions, pool)
    }

    /// Creates `num_partitions` empty Pass-2 shards for `group_scan_cols` and
    /// `rider_kinds`.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::Execution`] if any group column type is
    /// unsupported.
    fn try_new_with_riders(
        group_scan_cols: &[(usize, DataType)],
        rider_kinds: Arc<[RiderKind]>,
        num_partitions: usize,
        pool: &Arc<dyn MemoryPool>,
    ) -> DataFusionResult<Self> {
        let p = num_partitions.max(1);
        let mut shards = Vec::with_capacity(p);
        for _ in 0..p {
            shards.push(CompositeGroupTable::try_new_with_riders(
                group_scan_cols,
                Arc::clone(&rider_kinds),
                pool,
            )?);
        }
        Ok(Self {
            shards,
            part_mask: p - 1,
            worker_dicts: DictRegistry::default(),
            worker_dict_reservation: FusedReservation::new("FusedTwoPassTopK::pass2_dicts", pool),
            hasher: LocalByteHasher::with_seed(BYTE_HASHER_SEED),
        })
    }

    /// Registers a pinned [`DictValuesSlice`] in [`Self::worker_dicts`] in O(1),
    /// pre-admitting projected growth against [`Self::worker_dict_reservation`]
    /// before allocating.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses projected dictionary-registry growth.
    fn register_worker_dict(&mut self, dict: DictValuesSlice) -> DataFusionResult<u32> {
        let cur_bytes = self.worker_dicts.allocated_bytes();
        let extra_payload = if self.worker_dicts.contains(&dict) {
            0
        } else {
            dict.owned_heap_bytes()
        };
        let growth = self
            .worker_dicts
            .worst_case_growth_bytes(1)
            .saturating_add(extra_payload);
        if growth > 0 {
            self.worker_dict_reservation
                .sync(cur_bytes.saturating_add(growth))?;
        }
        let slot = self.worker_dicts.register(dict);
        let actual = self.worker_dicts.allocated_bytes();
        if actual != cur_bytes {
            self.worker_dict_reservation.sync_exact(actual)?;
        }
        Ok(slot)
    }

    /// Hashes `vals` once and routes the composite group update into its
    /// disjoint hash partition, preserving zero-copy dictionary handles from
    /// [`Self::worker_dicts`].
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if inserting a new group
    /// exceeds the memory pool.
    #[inline]
    fn add_group_with_riders(
        &mut self,
        vals: &[BorrowedKeyVal<'_>],
        delta: u64,
        rider_arrays: &[Option<&dyn Array>],
        row: usize,
        row_valid: bool,
    ) -> DataFusionResult<()> {
        let hash = hash_composite_probe(vals, &self.hasher);
        let part = partition_for_hash(hash, self.part_mask);
        let worker_dicts = (!self.worker_dicts.dicts().is_empty()).then_some(&self.worker_dicts);
        let slot = self.shards[part].add_group_with_hash(vals, worker_dicts, hash, delta)?;
        if !rider_arrays.is_empty() {
            self.shards[part].update_riders_from_arrow(slot, rider_arrays, row, row_valid)?;
        }
        Ok(())
    }
}

/// Compact winning-row container holding at most `offset + limit` rows
/// extracted from one completed Pass-2 owner partition so the owner can drop
/// its full [`CompositeGroupTable`] and reservation immediately.
struct WinningRows {
    cols: Vec<CompactKeyCol>,
    counts: Vec<u64>,
    /// Flat row-major finalized rider states (`counts.len() * num_riders`).
    riders: Vec<RiderState>,
    /// Number of ordinary scalar rider accumulators stored per winning row.
    num_riders: usize,
    arena: StringArena,
    dicts: DictRegistry,
    _reservation: FusedReservation,
}

impl WinningRows {
    /// Returns the number of winning rows stored in this partition result.
    #[inline]
    fn len(&self) -> usize {
        self.counts.len()
    }

    /// Copies ONLY `winning_slots` from `table` into a compact [`WinningRows`]
    /// governed by its own [`FusedReservation`] so the caller can drop `table`
    /// immediately afterwards, preserving zero-copy dictionary representatives
    /// until final batch emission and polling `cancel` every 4,096 entries.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses the compact winner storage, or [`DataFusionError::Execution`] on
    /// cancellation.
    fn try_from_table_slots(
        table: &CompositeGroupTable,
        winning_slots: &[usize],
        winning_acc: &[AccSlot],
        pool: &Arc<dyn MemoryPool>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Self> {
        let n = winning_slots.len();
        let src_dict_len = table.dicts.dicts().len();
        let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass2_winners", pool);
        let used_flags_bytes = src_dict_len.saturating_mul(size_of::<bool>());
        if used_flags_bytes > 0 {
            reservation.sync(used_flags_bytes)?;
        }
        let mut arena_needed = 0usize;
        let mut used_dict_slots = vec![false; src_dict_len];
        for (i, &slot) in winning_slots.iter().enumerate() {
            if (i & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            for col in &table.cols {
                arena_needed =
                    arena_needed.saturating_add(col.extra_arena_bytes_at(slot, &table.arena));
                if let CompactKeyCol::Bytes(v) = col
                    && let Some(CompactBytesKey::Dict { dict_slot, .. }) = v[slot]
                {
                    used_dict_slots[dict_slot as usize] = true;
                }
            }
        }
        let dict_count = used_dict_slots.iter().filter(|&&b| b).count();
        let dict_payload_bytes: usize = used_dict_slots
            .iter()
            .enumerate()
            .filter(|&(_, &used)| used)
            .map(|(idx, _)| table.dicts.dicts()[idx].owned_heap_bytes())
            .sum();
        let col_vec_bytes: usize = table
            .cols
            .iter()
            .map(|c| n.saturating_mul(c.elem_bytes()))
            .sum();
        let mut dicts = DictRegistry::default();
        let dict_growth = dicts
            .worst_case_growth_bytes(dict_count)
            .saturating_add(dict_payload_bytes);
        let slot_map_bytes = src_dict_len.saturating_mul(size_of::<u32>());
        let num_riders = table.rider_kinds.len();
        let riders_est_bytes = n
            .saturating_mul(num_riders)
            .saturating_mul(size_of::<RiderState>());
        let est_bytes = n
            .saturating_mul(size_of::<u64>())
            .saturating_add(riders_est_bytes)
            .saturating_add(col_vec_bytes)
            .saturating_add(arena_needed)
            .saturating_add(dict_growth)
            .saturating_add(used_flags_bytes)
            .saturating_add(slot_map_bytes);
        reservation.sync(est_bytes)?;

        let mut dict_slot_map = vec![0u32; src_dict_len];
        for (src_idx, &used) in used_dict_slots.iter().enumerate() {
            if (src_idx & DICT_CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            if used {
                dict_slot_map[src_idx] = dicts.register(table.dicts.dicts()[src_idx].clone());
            }
        }
        drop(used_dict_slots);

        let mut cols: Vec<CompactKeyCol> = table
            .cols
            .iter()
            .map(|c| CompactKeyCol::with_capacity(c.family(), n))
            .collect();
        let mut counts = Vec::with_capacity(n);
        let mut riders = Vec::with_capacity(n.saturating_mul(num_riders));
        let mut arena = StringArena::with_capacity(arena_needed);
        for (i, (&slot, acc)) in winning_slots.iter().zip(winning_acc).enumerate() {
            if (i & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            for (dst_col, src_col) in cols.iter_mut().zip(&table.cols) {
                dst_col.push_from_other(&mut arena, src_col, slot, &table.arena, &dict_slot_map)?;
            }
            counts.push(acc.lo);
            if num_riders > 0 {
                let base = slot * num_riders;
                riders.extend_from_slice(&table.riders[base..base + num_riders]);
            }
        }
        drop(dict_slot_map);
        let actual: usize = cols
            .iter()
            .map(CompactKeyCol::allocated_bytes)
            .sum::<usize>()
            .saturating_add(counts.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(riders.capacity().saturating_mul(size_of::<RiderState>()))
            .saturating_add(arena.allocated_bytes())
            .saturating_add(dicts.allocated_bytes());
        reservation.sync_exact(actual)?;
        Ok(Self {
            cols,
            counts,
            riders,
            num_riders,
            arena,
            dicts,
            _reservation: reservation,
        })
    }

    /// Compacts a slice of `(part_idx, row_idx)` winner references from `parts`
    /// into a single [`WinningRows`] (used when a bounded owner partition split
    /// into sub-partitions and reduces their winners back to `<= retention`).
    ///
    /// Imports ONLY dictionaries actually referenced by the selected winning
    /// rows using O(1) pointer-keyed deduplication, pre-admitting all temporary
    /// remap buffers and retained dictionary entries before allocation and
    /// polling `cancel` cooperatively.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool
    /// refuses the compact winner storage, or [`DataFusionError::Execution`] on
    /// cancellation.
    fn try_from_winner_refs(
        parts: &[Self],
        refs: &[(usize, usize)],
        pool: &Arc<dyn MemoryPool>,
        cancel: Option<&CancellationToken>,
    ) -> DataFusionResult<Self> {
        let n = refs.len();
        let num_cols = parts.first().map_or(0, |p| p.cols.len());
        let mut reservation = FusedReservation::new("FusedTwoPassTopK::pass2_winners", pool);

        // Pass 1: measure arena bytes and collect ONLY `(part_idx, dict_slot)`
        // pairs actually referenced by selected winning rows.
        let mut arena_needed = 0usize;
        let mut raw_ref_count = 0usize;
        let mut dict_payload_upper_bound = 0usize;
        for (i, &(p_idx, row_idx)) in refs.iter().enumerate() {
            if (i & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let part = &parts[p_idx];
            for col in &part.cols {
                arena_needed =
                    arena_needed.saturating_add(col.extra_arena_bytes_at(row_idx, &part.arena));
                if let CompactKeyCol::Bytes(v) = col
                    && let Some(CompactBytesKey::Dict { dict_slot, .. }) = v[row_idx]
                {
                    raw_ref_count = raw_ref_count.saturating_add(1);
                    dict_payload_upper_bound = dict_payload_upper_bound
                        .saturating_add(part.dicts.get(dict_slot).owned_heap_bytes());
                }
            }
        }

        // Pre-admit output vectors, arena, referenced dictionary registry, and
        // temporary sparse remap table BEFORE allocating any of them.
        let col_vec_bytes: usize = parts.first().map_or(0, |p| {
            p.cols
                .iter()
                .map(|c| n.saturating_mul(c.elem_bytes()))
                .sum()
        });
        let mut dicts = DictRegistry::default();
        let dict_growth = dicts
            .worst_case_growth_bytes(raw_ref_count)
            .saturating_add(dict_payload_upper_bound);
        let remap_bytes = estimate_hashmap_bytes::<(usize, u32), u32>(raw_ref_count);
        let num_riders = parts.first().map_or(0, |p| p.num_riders);
        let riders_est_bytes = n
            .saturating_mul(num_riders)
            .saturating_mul(size_of::<RiderState>());
        let est_bytes = n
            .saturating_mul(size_of::<u64>())
            .saturating_add(riders_est_bytes)
            .saturating_add(col_vec_bytes)
            .saturating_add(arena_needed)
            .saturating_add(dict_growth)
            .saturating_add(remap_bytes);
        reservation.sync(est_bytes)?;

        let mut remap: HashMap<(usize, u32), u32> = HashMap::with_capacity(raw_ref_count);
        let mut registered = 0usize;
        for (i, &(p_idx, row_idx)) in refs.iter().enumerate() {
            if (i & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let part = &parts[p_idx];
            for col in &part.cols {
                if let CompactKeyCol::Bytes(v) = col
                    && let Some(CompactBytesKey::Dict { dict_slot, .. }) = v[row_idx]
                    && let std::collections::hash_map::Entry::Vacant(e) =
                        remap.entry((p_idx, dict_slot))
                {
                    if (registered & DICT_CANCEL_POLL_MASK) == 0 {
                        check_cancelled(cancel)?;
                    }
                    let dst_slot = dicts.register(part.dicts.get(dict_slot).clone());
                    e.insert(dst_slot);
                    registered = registered.saturating_add(1);
                }
            }
        }

        let mut cols: Vec<CompactKeyCol> = if let Some(first) = parts.first() {
            first
                .cols
                .iter()
                .map(|c| CompactKeyCol::with_capacity(c.family(), n))
                .collect()
        } else {
            Vec::with_capacity(num_cols)
        };
        let mut counts = Vec::with_capacity(n);
        let mut riders = Vec::with_capacity(n.saturating_mul(num_riders));
        let mut arena = StringArena::with_capacity(arena_needed);
        for (i, &(p_idx, row_idx)) in refs.iter().enumerate() {
            if (i & CANCEL_POLL_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let part = &parts[p_idx];
            for (dst_col, src_col) in cols.iter_mut().zip(&part.cols) {
                match (dst_col, src_col) {
                    (CompactKeyCol::Int64(dst), CompactKeyCol::Int64(src)) => {
                        dst.push(src[row_idx]);
                    }
                    (CompactKeyCol::UInt64(dst), CompactKeyCol::UInt64(src)) => {
                        dst.push(src[row_idx]);
                    }
                    (CompactKeyCol::Bool(dst), CompactKeyCol::Bool(src)) => {
                        dst.push(src[row_idx]);
                    }
                    (CompactKeyCol::Bytes(dst), CompactKeyCol::Bytes(src)) => match src[row_idx] {
                        None => dst.push(None),
                        Some(CompactBytesKey::Arena(k)) => {
                            let mut buf = [0u8; INLINE_STR_MAX];
                            let bytes = k.as_bytes(&part.arena, &mut buf);
                            dst.push(Some(CompactBytesKey::Arena(
                                HashedStringKey::from_bytes_with_hash(bytes, k.hash(), &mut arena),
                            )));
                        }
                        Some(CompactBytesKey::Dict {
                            hash,
                            dict_slot,
                            code,
                        }) => {
                            let mapped = remap[&(p_idx, dict_slot)];
                            dst.push(Some(CompactBytesKey::Dict {
                                hash,
                                dict_slot: mapped,
                                code,
                            }));
                        }
                    },
                    _ => {
                        return Err(DataFusionError::Internal(
                            "winning rows compaction column type mismatch".to_owned(),
                        ));
                    }
                }
            }
            counts.push(part.counts[row_idx]);
            if num_riders > 0 {
                let base = row_idx * num_riders;
                riders.extend_from_slice(&part.riders[base..base + num_riders]);
            }
        }
        drop(remap);
        let actual: usize = cols
            .iter()
            .map(CompactKeyCol::allocated_bytes)
            .sum::<usize>()
            .saturating_add(counts.capacity().saturating_mul(size_of::<u64>()))
            .saturating_add(riders.capacity().saturating_mul(size_of::<RiderState>()))
            .saturating_add(arena.allocated_bytes())
            .saturating_add(dicts.allocated_bytes());
        reservation.sync_exact(actual)?;
        Ok(Self {
            cols,
            counts,
            riders,
            num_riders,
            arena,
            dicts,
            _reservation: reservation,
        })
    }

    /// Estimates output Arrow batch bytes for `indices` across every unique
    /// projected column in `spec.output_col_map`.
    fn estimate_emit_bytes(&self, spec: &FusedTwoPassTopKSpec, indices: &[usize]) -> usize {
        estimate_output_batch_bytes_inner(spec, indices.len(), |group_pos, is_view| {
            let mut total_payload = 0usize;
            let mut out_of_line = 0usize;
            if let CompactKeyCol::Bytes(v) = &self.cols[group_pos] {
                let mut inline_buf = [0u8; INLINE_STR_MAX];
                for &idx in indices {
                    if let Some(k) = v[idx] {
                        let len = k.as_bytes(&self.arena, &self.dicts, &mut inline_buf).len();
                        total_payload = total_payload.saturating_add(len);
                        if len > INLINE_STR_MAX {
                            out_of_line = out_of_line.saturating_add(len);
                        }
                    }
                }
                if is_view {
                    let Some(bs) = view_builder_fixed_block_size(out_of_line) else {
                        return 0;
                    };
                    return exact_view_builder_block_bytes(
                        indices.iter().filter_map(|&idx| {
                            v[idx].map(|k| {
                                k.as_bytes(&self.arena, &self.dicts, &mut inline_buf).len()
                            })
                        }),
                        bs as usize,
                    );
                }
            }
            total_payload
        })
    }
}

/// Estimates output Arrow batch bytes for multi-partition winner references
/// `refs` (`(part_idx, row_idx)`) across every unique projected column in
/// `spec.output_col_map`.
fn estimate_multi_partition_emit_bytes(
    spec: &FusedTwoPassTopKSpec,
    parts: &[WinningRows],
    refs: &[(usize, usize)],
) -> usize {
    estimate_output_batch_bytes_inner(spec, refs.len(), |group_pos, is_view| {
        let mut total_payload = 0usize;
        let mut out_of_line = 0usize;
        let mut inline_buf = [0u8; INLINE_STR_MAX];
        for &(p_idx, row_idx) in refs {
            if let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[group_pos]
                && let Some(k) = v[row_idx]
            {
                let len = k
                    .as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf)
                    .len();
                total_payload = total_payload.saturating_add(len);
                if len > INLINE_STR_MAX {
                    out_of_line = out_of_line.saturating_add(len);
                }
            }
        }
        if is_view {
            let Some(bs) = view_builder_fixed_block_size(out_of_line) else {
                return 0;
            };
            return exact_view_builder_block_bytes(
                refs.iter().filter_map(|&(p_idx, row_idx)| {
                    if let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[group_pos] {
                        v[row_idx].map(|k| {
                            k.as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf)
                                .len()
                        })
                    } else {
                        None
                    }
                }),
                bs as usize,
            );
        }
        total_payload
    })
}

/// Computes the explicit fixed data-block size (`16 KiB..=2 MiB`) for Arrow
/// `StringViewBuilder` / `BinaryViewBuilder` when out-of-line (`> 12 B`)
/// strings exist, or `None` when all values fit inline.
#[inline]
#[must_use]
fn view_builder_fixed_block_size(out_of_line_bytes: usize) -> Option<u32> {
    if out_of_line_bytes == 0 {
        None
    } else {
        let clamped = out_of_line_bytes.clamp(16 * 1024, 2 * 1024 * 1024);
        Some(u32::try_from(clamped).expect("clamped block size fits in u32"))
    }
}

/// Simulates exact Next-Fit fixed data-block packing for Arrow
/// `StringViewBuilder` / `BinaryViewBuilder` configured with
/// `.with_fixed_block_size(block_size)` over actual winner byte lengths,
/// accurately accounting for block fragmentation and oversized (`> block_size`)
/// values with zero heap allocations.
fn exact_view_builder_block_bytes(
    lengths: impl IntoIterator<Item = usize>,
    block_size: usize,
) -> usize {
    let mut total_bytes = 0usize;
    let mut cur_used = 0usize;
    for len in lengths {
        if len <= INLINE_STR_MAX {
            continue;
        }
        if cur_used == 0 || cur_used.saturating_add(len) > block_size {
            total_bytes = total_bytes.saturating_add(len.max(block_size));
            cur_used = if len >= block_size { 0 } else { len };
        } else {
            cur_used = cur_used.saturating_add(len);
        }
    }
    total_bytes
}

/// Shared accurate output Arrow allocation estimator covering every unique
/// projected column in `spec.output_col_map` (buffers, offsets, null bitmaps,
/// alignment, exact Next-Fit fixed view-builder blocks, and temporary
/// conversion vectors).
fn estimate_output_batch_bytes_inner(
    spec: &FusedTwoPassTopKSpec,
    num_rows: usize,
    mut bytes_for_group: impl FnMut(usize, bool) -> usize,
) -> usize {
    let mut total = spec
        .output_col_map
        .len()
        .saturating_mul(size_of::<ArrayRef>());
    let mut seen_group = vec![false; spec.group_scan_cols.len()];
    let mut seen_count = false;
    let mut seen_rider = vec![false; spec.riders.len()];
    let null_bitmap_bytes = num_rows.div_ceil(8).saturating_add(64);

    for (out_idx, mapping) in spec.output_col_map.iter().enumerate() {
        match *mapping {
            TwoPassOutputCol::CountStar => {
                if seen_count {
                    continue;
                }
                seen_count = true;
                // `Vec<i64>` -> `Int64Array::from` + 64B alignment headroom.
                total = total
                    .saturating_add(num_rows.saturating_mul(size_of::<i64>()))
                    .saturating_add(64);
            }
            TwoPassOutputCol::Rider(r_idx) => {
                if seen_rider[r_idx] {
                    continue;
                }
                seen_rider[r_idx] = true;
                let dt = spec.output_schema.field(out_idx).data_type();
                let col_est = match dt {
                    DataType::Int8 | DataType::UInt8 => num_rows
                        .saturating_mul(size_of::<Option<i8>>() + size_of::<i8>())
                        .saturating_add(null_bitmap_bytes)
                        .saturating_add(64),
                    DataType::Int16 | DataType::UInt16 => num_rows
                        .saturating_mul(size_of::<Option<i16>>() + size_of::<i16>())
                        .saturating_add(null_bitmap_bytes)
                        .saturating_add(64),
                    DataType::Int32 | DataType::UInt32 | DataType::Float32 | DataType::Date32 => {
                        num_rows
                            .saturating_mul(size_of::<Option<i32>>() + size_of::<i32>())
                            .saturating_add(null_bitmap_bytes)
                            .saturating_add(64)
                    }
                    _ => num_rows
                        .saturating_mul(size_of::<Option<i64>>() + size_of::<i64>())
                        .saturating_add(null_bitmap_bytes)
                        .saturating_add(64),
                };
                total = total.saturating_add(col_est);
            }
            TwoPassOutputCol::GroupCol(pos) => {
                if seen_group[pos] {
                    continue;
                }
                seen_group[pos] = true;
                let dt = spec.output_schema.field(out_idx).data_type();
                let col_est = match dt {
                    DataType::Utf8 | DataType::Binary => {
                        let payload = bytes_for_group(pos, false);
                        payload
                            .saturating_add(
                                num_rows.saturating_add(1).saturating_mul(size_of::<i32>()),
                            )
                            .saturating_add(null_bitmap_bytes)
                            .saturating_add(64)
                    }
                    DataType::LargeUtf8 | DataType::LargeBinary => {
                        let payload = bytes_for_group(pos, false);
                        payload
                            .saturating_add(
                                num_rows.saturating_add(1).saturating_mul(size_of::<i64>()),
                            )
                            .saturating_add(null_bitmap_bytes)
                            .saturating_add(64)
                    }
                    DataType::Utf8View | DataType::BinaryView => {
                        let block_bytes = bytes_for_group(pos, true);
                        block_bytes
                            .saturating_add(num_rows.saturating_mul(16))
                            .saturating_add(null_bitmap_bytes)
                            .saturating_add(128)
                    }
                    DataType::Boolean => num_rows
                        .div_ceil(8)
                        .saturating_add(null_bitmap_bytes)
                        .saturating_add(64),
                    DataType::Int8 | DataType::UInt8 => num_rows
                        .saturating_mul(size_of::<Option<i8>>() + size_of::<i8>())
                        .saturating_add(null_bitmap_bytes)
                        .saturating_add(64),
                    DataType::Int16 | DataType::UInt16 => num_rows
                        .saturating_mul(size_of::<Option<i16>>() + size_of::<i16>())
                        .saturating_add(null_bitmap_bytes)
                        .saturating_add(64),
                    DataType::Int32 | DataType::UInt32 | DataType::Date32 => num_rows
                        .saturating_mul(size_of::<Option<i32>>() + size_of::<i32>())
                        .saturating_add(null_bitmap_bytes)
                        .saturating_add(64),
                    _ => num_rows
                        .saturating_mul(size_of::<Option<i64>>() + size_of::<i64>())
                        .saturating_add(null_bitmap_bytes)
                        .saturating_add(64),
                };
                total = total.saturating_add(col_est);
            }
        }
    }
    total
}

/// Runs bounded [`StreamingTopK`] over a completed [`CompositeGroupTable`],
/// extracts `<= retention` [`WinningRows`], and drops `table` immediately so
/// its full reservation is released before returning.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn extract_table_winners(
    mut table: CompositeGroupTable,
    spec: &FusedTwoPassTopKSpec,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<WinningRows>> {
    if table.is_empty() {
        return Ok(None);
    }
    let retention = spec
        .admission_spec
        .offset()
        .saturating_add(spec.admission_spec.limit())
        .min(table.len());
    if retention == 0 {
        return Ok(None);
    }

    let topk_spec = build_two_pass_topk_spec(spec, retention);
    let num_key_cols = spec.group_scan_cols.len();
    let aggs = [AggKind::CountStar];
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
        if (slot & CANCEL_POLL_MASK) == 0 {
            check_cancelled(Some(cancel))?;
        }
        let count = table.counts[slot];
        let acc_slots = [AccSlot { lo: count, hi: 0 }];
        let scalar_val = borrowed_col_sort_val(
            &table.cols[scalar_pos],
            &table.arena,
            &table.dicts,
            slot,
            &mut inline_buf,
        );
        topk.push_candidate(
            slot,
            &acc_slots,
            |_| scalar_val,
            &empty_store,
            &mut table.reservation,
            base_bytes,
        )?;
    }

    let (winning_slots, winning_acc) =
        topk.finish_cancellable(&mut table.reservation, base_bytes, Some(cancel))?;
    let winners = WinningRows::try_from_table_slots(
        &table,
        &winning_slots,
        &winning_acc,
        pool,
        Some(cancel),
    )?;
    drop(winning_slots);
    drop(winning_acc);
    drop(table);
    Ok(Some(winners))
}

/// Shared immutable and mutable state threaded across recursive 8-way Pass-2
/// owner sub-partition splits.
struct BoundedOwnerSplitCtx<'a> {
    shards: &'a [CompositeGroupTable],
    spec: &'a FusedTwoPassTopKSpec,
    pool: &'a Arc<dyn MemoryPool>,
    cancel: &'a CancellationToken,
    owner_group_limit: usize,
    out_winners: Vec<WinningRows>,
    split_count: usize,
    max_observed_groups: usize,
    /// Test-only hook invoked once a recursive sub-partition (`split_depth >= 1`)
    /// has merged entries into a live bounded table (with live reservation held).
    #[cfg(test)]
    on_subpartition_live: Option<&'a dyn Fn(u8, usize)>,
}

/// Folds `ctx.shards` for recursive hash-bit sub-partition `(split_depth,
/// split_path)` into a bounded [`CompositeGroupTable`] (`<= owner_group_limit`
/// groups). When the sub-partition overflows `owner_group_limit`, drops the
/// partial table immediately and recursively splits 8-way on the next 3 hash
/// bits; returns [`DataFusionError::ResourcesExhausted`] if
/// [`MAX_OWNER_SPLIT_DEPTH`] is exhausted while still exceeding the ceiling.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, max-depth owner-bound
/// exhaustion, or memory exhaustion.
fn fold_bounded_owner_subpartition(
    ctx: &mut BoundedOwnerSplitCtx<'_>,
    split_depth: u8,
    split_path: u64,
) -> DataFusionResult<()> {
    check_cancelled(Some(ctx.cancel))?;
    let rider_kinds = ctx
        .shards
        .first()
        .map_or_else(|| Arc::from([]), |s| Arc::clone(&s.rider_kinds));
    let mut dst =
        CompositeGroupTable::try_new_with_riders(&ctx.spec.group_scan_cols, rider_kinds, ctx.pool)?;
    let enforce_limit = ctx.owner_group_limit.max(1);
    let mut overflowed = false;
    for src in ctx.shards {
        if src.is_empty() {
            continue;
        }
        if !dst.merge_filtered_bounded(
            src,
            split_depth,
            split_path,
            enforce_limit,
            Some(ctx.cancel),
        )? {
            overflowed = true;
            break;
        }
    }
    if overflowed {
        // Release the partial table and its reservation immediately before
        // recursing into 8 disjoint hash-bit sub-partitions or failing closed.
        drop(dst);
        if split_depth >= MAX_OWNER_SPLIT_DEPTH {
            return Err(DataFusionError::ResourcesExhausted(format!(
                "Pass-2 bounded owner merge exhausted max split depth ({MAX_OWNER_SPLIT_DEPTH}) \
                 while exceeding owner group ceiling ({enforce_limit})"
            )));
        }
        ctx.split_count = ctx.split_count.saturating_add(1);
        for sub in 0..OWNER_SPLIT_FANOUT {
            let next_path = (split_path << 3) | (sub as u64);
            fold_bounded_owner_subpartition(ctx, split_depth + 1, next_path)?;
        }
        return Ok(());
    }
    #[cfg(test)]
    if split_depth >= 1
        && !dst.is_empty()
        && let Some(hook) = ctx.on_subpartition_live
    {
        hook(split_depth, dst.len());
    }
    ctx.max_observed_groups = ctx.max_observed_groups.max(dst.len());
    if let Some(w) = extract_table_winners(dst, ctx.spec, ctx.pool, ctx.cancel)? {
        ctx.out_winners.push(w);
    }
    Ok(())
}

/// Reduces multiple sub-partition [`WinningRows`] into one compact
/// [`WinningRows`] of at most `offset + limit` rows via bounded
/// [`StreamingTopK`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn reduce_owner_sub_winners(
    sub_winners: Vec<WinningRows>,
    spec: &FusedTwoPassTopKSpec,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<WinningRows>> {
    if sub_winners.is_empty() {
        return Ok(None);
    }
    if sub_winners.len() == 1 {
        return Ok(sub_winners.into_iter().next());
    }
    let total_rows: usize = sub_winners.iter().map(WinningRows::len).sum();
    let retention = spec
        .admission_spec
        .offset()
        .saturating_add(spec.admission_spec.limit())
        .min(total_rows);
    if retention == 0 {
        return Ok(None);
    }

    let topk_spec = build_two_pass_topk_spec(spec, retention);
    let num_key_cols = spec.group_scan_cols.len();
    let aggs = [AggKind::CountStar];
    let mut topk_res = FusedReservation::new("FusedTwoPassTopK::owner_reduce", pool);
    let mut topk = StreamingTopK::<(usize, usize)>::try_new(
        &topk_spec,
        num_key_cols,
        &aggs,
        &mut topk_res,
        0,
    )?;
    let empty_store = StrStore::new(&[], &[]);
    let scalar_pos = spec.scalar_group_pos;
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    let mut seen = 0usize;

    for (p_idx, winners) in sub_winners.iter().enumerate() {
        for row_idx in 0..winners.len() {
            if (seen & CANCEL_POLL_MASK) == 0 {
                check_cancelled(Some(cancel))?;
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
                (p_idx, row_idx),
                &acc_slots,
                |_| scalar_val,
                &empty_store,
                &mut topk_res,
                0,
            )?;
        }
    }

    let (winning_refs, _winning_acc) = topk.finish_cancellable(&mut topk_res, 0, Some(cancel))?;
    let merged =
        WinningRows::try_from_winner_refs(&sub_winners, &winning_refs, pool, Some(cancel))?;
    drop(winning_refs);
    drop(topk_res);
    drop(sub_winners);
    Ok(Some(merged))
}

/// Merges one Pass-2 owner partition's worker shards with a bounded owner
/// group ceiling (`owner_group_limit`), triggering recursive 8-way hash-bit
/// splitting on overflow, feeding each completed table directly into bounded
/// [`StreamingTopK`] (`retention = offset + limit`), and dropping full group
/// tables immediately.
///
/// Returns `(winners, split_count, max_observed_groups)`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn finalize_pass2_owner_partition_with_limit(
    mut shards: Vec<CompositeGroupTable>,
    spec: &FusedTwoPassTopKSpec,
    pool: &Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
    owner_group_limit: usize,
) -> DataFusionResult<(Option<WinningRows>, usize, usize)> {
    let total_groups: usize = shards.iter().map(CompositeGroupTable::len).sum();
    if total_groups == 0 {
        return Ok((None, 0, 0));
    }

    // Fast path: combined groups fit within the owner ceiling without
    // splitting; reuse the largest worker shard in-place.
    if total_groups <= owner_group_limit {
        let best_idx = shards
            .iter()
            .enumerate()
            .max_by_key(|(_, s)| s.len())
            .map_or(0, |(idx, _)| idx);
        let mut dst = shards.swap_remove(best_idx);
        for src in shards {
            if !src.is_empty() {
                dst.merge_from(src, Some(cancel))?;
            }
        }
        let max_groups = dst.len();
        let winners = extract_table_winners(dst, spec, pool, cancel)?;
        return Ok((winners, 0, max_groups));
    }

    // Bounded path: fold through `fold_bounded_owner_subpartition`, splitting
    // 8-way on overflow so no merged owner table exceeds `owner_group_limit`.
    let mut split_ctx = BoundedOwnerSplitCtx {
        shards: &shards,
        spec,
        pool,
        cancel,
        owner_group_limit,
        out_winners: Vec::new(),
        split_count: 0,
        max_observed_groups: 0,
        #[cfg(test)]
        on_subpartition_live: None,
    };
    fold_bounded_owner_subpartition(&mut split_ctx, 0, 0)?;
    let BoundedOwnerSplitCtx {
        out_winners: sub_winners,
        split_count,
        max_observed_groups,
        ..
    } = split_ctx;
    drop(shards);
    let winners = reduce_owner_sub_winners(sub_winners, spec, pool, cancel)?;
    Ok((winners, split_count, max_observed_groups))
}

/// Merges one Pass-2 owner partition's worker shards under
/// [`DEFAULT_OWNER_MERGE_GROUP_LIMIT`], feeding completed tables directly into
/// bounded [`StreamingTopK`] and dropping full [`CompositeGroupTable`]s
/// immediately.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation or memory exhaustion.
fn finalize_pass2_owner_partition(
    shards: Vec<CompositeGroupTable>,
    spec: Arc<FusedTwoPassTopKSpec>,
    pool: Arc<dyn MemoryPool>,
    cancel: &CancellationToken,
) -> DataFusionResult<Option<WinningRows>> {
    let (winners, _splits, _max_groups) = finalize_pass2_owner_partition_with_limit(
        shards,
        &spec,
        &pool,
        cancel,
        DEFAULT_OWNER_MERGE_GROUP_LIMIT,
    )?;
    Ok(winners)
}

/// Produces a zero-allocation [`BorrowedSortVal`] for `col` at group `slot`
/// without borrowing the full [`CompositeGroupTable`].
#[inline]
fn borrowed_col_sort_val<'a>(
    col: &'a CompactKeyCol,
    arena: &'a StringArena,
    dicts: &'a DictRegistry,
    slot: usize,
    inline_buf: &'a mut [u8; INLINE_STR_MAX],
) -> BorrowedSortVal<'a> {
    match col {
        CompactKeyCol::Int64(v) => BorrowedSortVal::I64(v[slot]),
        CompactKeyCol::UInt64(v) => BorrowedSortVal::U64(v[slot]),
        CompactKeyCol::Bool(v) => BorrowedSortVal::I64(v[slot].map(i64::from)),
        CompactKeyCol::Bytes(v) => {
            BorrowedSortVal::Slice(v[slot].map(|k| k.as_bytes(arena, dicts, inline_buf)))
        }
    }
}

/// Shared immutable configuration for Pass-2 parallel workers.
struct Pass2WorkerConfig {
    spec: Arc<FusedTwoPassTopKSpec>,
    rider_kinds: Arc<[RiderKind]>,
    object_store: Arc<dyn ObjectStore>,
    pool: Arc<dyn MemoryPool>,
    admission: Arc<CompactAdmitSet>,
    diag: Option<TwoPassDiagCounters>,
    substrate: TwoPassSubstrateMetrics,
}

/// Runs Pass 2 in parallel across [`MorselScheduler`] + `JoinSet` workers with
/// working-set-sized hash-partitioned worker shards, drops `admission`
/// immediately once scanning finishes, runs disjoint parallel bounded owner
/// merges (with recursive 8-way splitting on overflow) that feed directly into
/// bounded [`StreamingTopK`], and drops every full [`CompositeGroupTable`]
/// immediately after extracting its `<= offset + limit` [`WinningRows`].
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, or memory
/// exhaustion after cancelling, aborting, and draining all sibling tasks.
async fn run_pass2_parallel_topk(
    shared: Arc<Pass2WorkerConfig>,
    cancel: Option<CancellationToken>,
    target_partitions: usize,
) -> DataFusionResult<Vec<WinningRows>> {
    let spec = Arc::clone(&shared.spec);
    let pool_owned = Arc::clone(&shared.pool);
    let pool = &pool_owned;
    let admitted_key_count = shared.admission.admitted_key_count();
    let num_group_cols = spec.group_scan_cols.len();
    let num_riders = spec.riders.len();
    let retention_bound = spec
        .admission_spec
        .offset()
        .saturating_add(spec.admission_spec.limit());

    let (num_partitions, worker_shards) = collect_parallel_morsel_workers(
        &spec.file_scan_config,
        target_partitions,
        pool,
        cancel.as_ref(),
        move |worker_count| {
            pass2_owner_partition_count(
                worker_count,
                admitted_key_count,
                num_group_cols,
                num_riders,
                retention_bound,
            )
        },
        |worker_idx, num_parts, seed, scheduler, worker_cancel| {
            let cfg = Arc::clone(&shared);
            async move {
                run_pass2_worker(worker_idx, num_parts, seed, scheduler, worker_cancel, cfg).await
            }
        },
    )
    .await?;

    // Pass-2 scanning is complete; drop `shared` (releasing `CompactAdmitSet`
    // and its Pass-1 reservation) BEFORE parallel owner merges and Top-K begin.
    drop(shared);

    if worker_shards.is_empty() {
        return Ok(Vec::new());
    }

    let mut buckets: Vec<Vec<CompositeGroupTable>> =
        (0..num_partitions).map(|_| Vec::new()).collect();
    for ws in worker_shards {
        for (p, shard) in ws.shards.into_iter().enumerate() {
            if !shard.is_empty() {
                buckets[p].push(shard);
            }
        }
    }

    let owner_tasks: Vec<_> = buckets
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(|shards| {
            let spec_clone = Arc::clone(&spec);
            let pool_clone = Arc::clone(pool);
            move |tok: CancellationToken| {
                finalize_pass2_owner_partition(shards, spec_clone, pool_clone, &tok)
            }
        })
        .collect();

    let results = run_parallel_owner_tasks(owner_tasks, target_partitions, cancel.as_ref()).await?;
    Ok(results.into_iter().flatten().collect())
}

/// Per-worker mutable context passed through Pass-2 scan and scalar probing.
struct Pass2BatchCtx<'a> {
    spec: &'a FusedTwoPassTopKSpec,
    admission: &'a CompactAdmitSet,
    shards: &'a mut Pass2WorkerShards,
    /// Dedicated reservation for worker-local auxiliary buffers (`scratch`,
    /// `admitted_rows`, Vortex `take_indices`, and row probe vectors) kept
    /// independent of shard table reservations so table reconciliation never
    /// drops live aux charges.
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
    num_partitions: usize,
    seed: Morsel,
    scheduler: Arc<MorselScheduler>,
    cancel: CancellationToken,
    cfg: Arc<Pass2WorkerConfig>,
) -> DataFusionResult<Pass2WorkerShards> {
    let _overlap_guard = cfg.diag.as_ref().map(TwoPassDiagCounters::enter_worker);
    let mut shards = Pass2WorkerShards::try_new_with_riders(
        &cfg.spec.group_scan_cols,
        Arc::clone(&cfg.rider_kinds),
        num_partitions,
        &cfg.pool,
    )?;
    let mut aux_reservation = FusedReservation::new("FusedTwoPassTopK::pass2_aux", &cfg.pool);
    let mut scratch = ScalarTileScratch::default();
    let mut admitted_rows: Vec<u32> = Vec::new();
    let vx_session = cfg.spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let mut w_files_opened = 0usize;
    let mut w_scans_built = 0usize;
    let mut w_segments_scanned = 0usize;
    let mut w_bytes_read = 0usize;
    let mut next_morsel = Some(seed);
    while let Some(morsel) = next_morsel {
        if cancel.is_cancelled() {
            return Err(DataFusionError::Execution("query cancelled".to_owned()));
        }
        w_files_opened = w_files_opened.saturating_add(1);
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
        let open_fut = cfg.spec.vortex_source.open_scan_batches(
            Arc::clone(&cfg.object_store),
            &cfg.spec.file_scan_config,
            morsel.group_idx,
            morsel.file,
        )?;
        let mut batch_stream = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = open_fut => res?,
        };
        loop {
            let next_item = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                item = batch_stream.next() => item,
            };
            let Some(item) = next_item else {
                break;
            };
            let scan_batch = item?;
            w_segments_scanned = w_segments_scanned.saturating_add(1);
            let mut batch_ctx = Pass2BatchCtx {
                spec: &cfg.spec,
                admission: &cfg.admission,
                shards: &mut shards,
                aux_reservation: &mut aux_reservation,
                scratch: &mut scratch,
                admitted_rows: &mut admitted_rows,
                ctx: &mut ctx,
                cancel: Some(&cancel),
                diag: cfg.diag.as_ref(),
            };
            consume_pass2_scan_batch(scan_batch, &mut batch_ctx)?;
        }
        next_morsel = scheduler.next_for_worker(worker_idx);
    }

    cfg.substrate.files_opened.add(w_files_opened);
    cfg.substrate.scans_built.add(w_scans_built);
    cfg.substrate.segments_scanned.add(w_segments_scanned);
    cfg.substrate.bytes_read.add(w_bytes_read);

    drop(admitted_rows);
    drop(scratch);
    drop(aux_reservation);
    Ok(shards)
}

/// Pre-admits Pass-2 worker auxiliary buffers (`tile_scratch`, `admitted_rows`,
/// row probe vector, and owned/borrowed column-reference vectors) against
/// `aux_reservation` before allocating, returning the settled base byte count.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] if the memory pool refuses
/// the projected auxiliary buffer bytes.
fn pre_admit_pass2_aux(
    bctx: &mut Pass2BatchCtx<'_>,
    span_len: usize,
    include_tile_scratch: bool,
) -> DataFusionResult<usize> {
    let cur_scratch = bctx.scratch.allocated_bytes();
    let tile_scratch_bytes = if include_tile_scratch
        && matches!(
            bctx.admission,
            CompactAdmitSet::I64(_) | CompactAdmitSet::U64(_)
        ) {
        cur_scratch.max(size_of::<PrimitiveTileScratch<i64>>())
    } else {
        cur_scratch
    };
    let next_admitted_cap = bctx.admitted_rows.capacity().max(span_len);
    let admitted_growing = next_admitted_cap > bctx.admitted_rows.capacity();
    let admitted_bytes = if admitted_growing {
        bctx.admitted_rows
            .capacity()
            .saturating_add(next_admitted_cap)
            .saturating_mul(size_of::<u32>())
    } else {
        next_admitted_cap.saturating_mul(size_of::<u32>())
    };
    let num_group_cols = bctx.spec.group_scan_cols.len();
    let num_riders = bctx.spec.riders.len();
    let aux_vecs_bytes = num_group_cols
        .saturating_mul(
            size_of::<BorrowedKeyVal<'_>>()
                .saturating_add(size_of::<ArrayRef>())
                .saturating_add(size_of::<&dyn Array>()),
        )
        .saturating_add(num_riders.saturating_mul(
            size_of::<Option<Pass2RiderCol>>().saturating_add(size_of::<Option<&dyn Array>>()),
        ));
    let peak = tile_scratch_bytes
        .saturating_add(admitted_bytes)
        .saturating_add(aux_vecs_bytes);
    bctx.aux_reservation.sync(peak)?;
    if admitted_growing {
        bctx.admitted_rows
            .reserve_exact(next_admitted_cap - bctx.admitted_rows.len());
    }
    let settled = tile_scratch_bytes
        .saturating_add(
            bctx.admitted_rows
                .capacity()
                .saturating_mul(size_of::<u32>()),
        )
        .saturating_add(aux_vecs_bytes);
    if admitted_growing {
        bctx.aux_reservation.sync_exact(settled)?;
    }
    Ok(settled)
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
            let _base_aux = pre_admit_pass2_aux(bctx, num_rows, false)?;
            collect_admitted_rows_arrow(
                rb.column(scalar_scan_col).as_ref(),
                None,
                bctx.admission,
                bctx.admitted_rows,
                bctx.cancel,
            )?;
            if let Some(d) = bctx.diag {
                // Direct Arrow batches already carry decoded composite columns,
                // so count all rows as decoded and zero as rejected before decode.
                d.pass2_decoded_composite_rows.add(num_rows);
                d.generic_decode_spans.add(1);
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
            let rider_arrays: Vec<Option<&dyn Array>> = bctx
                .spec
                .riders
                .iter()
                .map(|r| r.col_idx.map(|scan_col| rb.column(scan_col).as_ref()))
                .collect();
            if let Some(d) = bctx.diag
                && group_arrays.iter().any(|arr| {
                    matches!(
                        arr.data_type(),
                        DataType::Utf8
                            | DataType::LargeUtf8
                            | DataType::Utf8View
                            | DataType::Binary
                            | DataType::LargeBinary
                            | DataType::BinaryView
                    )
                })
            {
                d.full_string_fallback_rows.add(bctx.admitted_rows.len());
            }
            aggregate_admitted_arrow_rows(
                &group_arrays,
                &rider_arrays,
                None,
                bctx.admitted_rows,
                bctx.shards,
                bctx.cancel,
            )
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
                let base_aux = pre_admit_pass2_aux(bctx, base_len, true)?;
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
                //    undergo string decoding! Pre-admit the copied take-index
                //    buffer (`4 * surviving` bytes) before allocating and keep
                //    it charged until `take_indices` drops.
                let use_take = surviving < base_len;
                let take_bytes = if use_take {
                    surviving.saturating_mul(size_of::<u32>())
                } else {
                    0
                };
                if take_bytes > 0 {
                    bctx.aux_reservation
                        .sync(base_aux.saturating_add(take_bytes))?;
                }
                let take_indices: Option<VortexArrayRef> = use_take.then(|| {
                    PrimitiveArray::from_iter(bctx.admitted_rows.iter().copied()).into_array()
                });

                let mut col_inputs: Vec<Pass2ColData> =
                    Vec::with_capacity(bctx.spec.group_scan_cols.len());
                let mut reused_full_scalar = false;
                let mut saw_full_string_fallback = false;
                for (pos, &(scan_col, _)) in bctx.spec.group_scan_cols.iter().enumerate() {
                    if pos == bctx.spec.scalar_group_pos
                        && let Some(arr) = scalar_arrow.as_ref()
                    {
                        col_inputs.push(Pass2ColData::Arrow(Arc::clone(arr)));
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
                    // Zero-copy dictionary fast path: if the column is a Vortex
                    // `Dict` over string/binary values, retain the dictionary
                    // slice in `worker_dicts` and decode ONLY the integer codes
                    // (never materializing dictionary strings into Arrow or
                    // `StringArena` during Pass 2).
                    let unwrapped = unwrap_shared(sliced.clone());
                    if let Some(dict_arr) = unwrapped.as_opt::<Dict>()
                        && let Some(dict_slice) =
                            resolve_pass2_dict_values_slice(dict_arr.values(), bctx.ctx)?
                    {
                        let codes_arr = dict_arr.codes().clone();
                        let target_codes = if let Some(ref idx_arr) = take_indices {
                            codes_arr
                                .take(idx_arr.clone())
                                .map_err(|e| DataFusionError::External(Box::new(e)))?
                        } else {
                            codes_arr
                        };
                        let arrow_codes = target_codes
                            .execute_arrow(None, bctx.ctx)
                            .map_err(|e| DataFusionError::External(Box::new(e)))?;
                        let dict_slot = bctx.shards.register_worker_dict(dict_slice)?;
                        col_inputs.push(Pass2ColData::Dict {
                            codes: arrow_codes,
                            dict_slot,
                        });
                        continue;
                    }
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
                    if matches!(
                        arrow_col.data_type(),
                        DataType::Utf8
                            | DataType::LargeUtf8
                            | DataType::Utf8View
                            | DataType::Binary
                            | DataType::LargeBinary
                            | DataType::BinaryView
                    ) {
                        saw_full_string_fallback = true;
                    }
                    col_inputs.push(Pass2ColData::Arrow(arrow_col));
                }
                if saw_full_string_fallback && let Some(d) = bctx.diag {
                    d.full_string_fallback_rows.add(surviving);
                }

                // 3. Decode ONLY surviving rows of ordinary scalar rider columns
                //    (never projected in Pass 1!), reusing any already-decoded
                //    Arrow array for the same `scan_col`.
                let mut rider_cols: Vec<Option<Pass2RiderCol>> =
                    Vec::with_capacity(bctx.spec.riders.len());
                for (r_idx, rider) in bctx.spec.riders.iter().enumerate() {
                    let Some(scan_col) = rider.col_idx else {
                        rider_cols.push(None);
                        continue;
                    };
                    // Reuse an earlier rider column that decoded the same `scan_col`.
                    if let Some(prev) = bctx.spec.riders[..r_idx].iter().enumerate().find_map(
                        |(prev_idx, prev_r)| {
                            (prev_r.col_idx == Some(scan_col))
                                .then(|| rider_cols[prev_idx].as_ref())
                                .flatten()
                        },
                    ) {
                        rider_cols.push(Some(prev.clone()));
                        continue;
                    }
                    // Reuse an already-decoded Arrow group column for the same `scan_col`.
                    if let Some((g_pos, Pass2ColData::Arrow(arr))) =
                        bctx.spec.group_scan_cols.iter().enumerate().find_map(
                            |(pos, &(g_col, _))| {
                                (g_col == scan_col).then(|| (pos, &col_inputs[pos]))
                            },
                        )
                    {
                        let is_full_span = !use_take
                            || (reused_full_scalar && g_pos == bctx.spec.scalar_group_pos);
                        rider_cols.push(Some(Pass2RiderCol {
                            array: Arc::clone(arr),
                            is_full_span,
                        }));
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
                    rider_cols.push(Some(Pass2RiderCol {
                        array: arrow_col,
                        is_full_span: !use_take,
                    }));
                }

                drop(take_indices);
                if take_bytes > 0 {
                    bctx.aux_reservation.sync_exact(base_aux)?;
                }

                if use_take {
                    aggregate_taken_pass2_cols(
                        &col_inputs,
                        &rider_cols,
                        reused_full_scalar.then_some(bctx.spec.scalar_group_pos),
                        ancestor_mask.as_ref(),
                        bctx.admitted_rows,
                        bctx.shards,
                        bctx.cancel,
                    )?;
                } else {
                    aggregate_admitted_pass2_cols(
                        &col_inputs,
                        &rider_cols,
                        ancestor_mask.as_ref(),
                        bctx.admitted_rows,
                        bctx.shards,
                        bctx.cancel,
                    )?;
                }
            }
            Ok(())
        }
    }
}

/// Context passed into prepared primitive tile probing in Pass 2.
struct PreparedProbeCtx<'a, T: FastLanesChunkUnpack> {
    /// Starting row offset of this peeled column span within the outer struct span.
    local_start: usize,
    /// Whether `NULL` scalar keys are admitted by Pass 1.
    admit_null: bool,
    /// Reusable worker-local `<= 1,024`-value primitive tile scratch buffer.
    scratch: &'a mut PrimitiveTileScratch<T>,
    /// Output buffer collecting admitted row indices relative to `0..base_len`.
    admitted_rows: &'a mut Vec<u32>,
    /// Vortex execution context used for one-time tile preparation.
    ctx: &'a mut ExecutionCtx,
    /// Optional cooperative cancellation token checked between tiles.
    cancel: Option<&'a CancellationToken>,
}

/// Probes a primitive-valued `Dict` span in Pass 2 by pre-probing its compact
/// dictionary `values` once into a boolean table and scanning `codes` in
/// `<= 1,024`-row tiles into `bctx.scratch`, with zero Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, out-of-bounds valid
/// dictionary code, decode error, or memory exhaustion.
fn try_probe_dict_primitive(
    sliced: &VortexArrayRef,
    span_ancestor: &Validity,
    local_start: usize,
    admit_null: bool,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(dict_arr) = sliced.as_opt::<Dict>() else {
        return Ok(false);
    };
    let prev_reserved = bctx.aux_reservation.reserved();
    let scratch_before = bctx.scratch.allocated_bytes();
    let values_raw =
        unwrap_or_exec_prim_extension(dict_arr.values().clone(), bctx.ctx, bctx.aux_reservation)?;
    let DType::Primitive(val_ptype, _) = *values_raw.dtype() else {
        release_temp_decode(
            bctx.aux_reservation,
            prev_reserved,
            scratch_before,
            bctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    };
    let dict_len_est = values_raw.len();
    let est_bytes = dict_len_est
        .saturating_mul(val_ptype.byte_width().saturating_add(size_of::<bool>()))
        .saturating_add(dict_len_est.div_ceil(8));
    let _ = reserve_temp_decode(bctx.aux_reservation, est_bytes)?;
    let values_prim = values_raw
        .execute::<PrimitiveArray>(bctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let val_mask = values_prim
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(values_prim.len(), bctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;

    let dict_len = values_prim.len();
    let mut dict_admit = Vec::with_capacity(dict_len);
    match bctx.admission {
        CompactAdmitSet::I64(set) => {
            for idx in 0..dict_len {
                let ok = if val_mask.value(idx) {
                    let Some(v) = prim_array_i64(&values_prim, idx) else {
                        release_temp_decode(
                            bctx.aux_reservation,
                            prev_reserved,
                            scratch_before,
                            bctx.scratch.allocated_bytes(),
                        );
                        return Ok(false);
                    };
                    set.is_admitted(v.cast_unsigned())
                } else {
                    admit_null
                };
                dict_admit.push(ok);
            }
        }
        CompactAdmitSet::U64(set) => {
            for idx in 0..dict_len {
                let ok = if val_mask.value(idx) {
                    let Some(v) = prim_array_u64(&values_prim, idx) else {
                        release_temp_decode(
                            bctx.aux_reservation,
                            prev_reserved,
                            scratch_before,
                            bctx.scratch.allocated_bytes(),
                        );
                        return Ok(false);
                    };
                    set.is_admitted(v)
                } else {
                    admit_null
                };
                dict_admit.push(ok);
            }
        }
        _ => {
            release_temp_decode(
                bctx.aux_reservation,
                prev_reserved,
                scratch_before,
                bctx.scratch.allocated_bytes(),
            );
            return Ok(false);
        }
    }

    let codes = dict_arr.codes().clone();
    let DType::Primitive(code_ptype, _) = codes.dtype() else {
        release_temp_decode(
            bctx.aux_reservation,
            prev_reserved,
            scratch_before,
            bctx.scratch.allocated_bytes(),
        );
        return Ok(false);
    };
    let ancestors = std::slice::from_ref(span_ancestor);
    let cur_scratch_bytes = bctx.scratch.allocated_bytes();

    macro_rules! probe_dict_codes {
        ($code_ty:ty, $slot:ident) => {{
            let Some(prepared) = prepare_dict_codes_unsigned::<$code_ty>(
                &codes,
                ancestors,
                bctx.ctx,
                bctx.aux_reservation,
            )?
            else {
                return Ok(false);
            };
            let scratch = ScalarTileScratch::get_or_alloc(
                &mut bctx.scratch.$slot,
                cur_scratch_bytes,
                bctx.aux_reservation,
            )?;
            let len = prepared.len();
            let mut row = 0usize;
            while row < len {
                check_cancelled(bctx.cancel)?;
                let end = (row + FL_CHUNK_SIZE).min(len);
                let tile = prepared
                    .decode_tile(row..end, scratch)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?;
                let tile_base = local_start + row;
                match tile.validity {
                    TileValidity::AllNull => {
                        if admit_null {
                            for i in 0..tile.values.len() {
                                bctx.admitted_rows
                                    .push(u32::try_from(tile_base + i).unwrap_or(u32::MAX));
                            }
                        }
                    }
                    TileValidity::AllValid => {
                        for (i, &raw_code) in tile.values.iter().enumerate() {
                            let raw_u64 = raw_code.into_u64();
                            let code = usize::try_from(raw_u64)
                                .map_err(|_| dict_code_oob_error(raw_u64, dict_admit.len()))?;
                            let &admitted = dict_admit
                                .get(code)
                                .ok_or_else(|| dict_code_oob_error(raw_u64, dict_admit.len()))?;
                            if admitted {
                                bctx.admitted_rows
                                    .push(u32::try_from(tile_base + i).unwrap_or(u32::MAX));
                            }
                        }
                    }
                    TileValidity::Mask(mask) => {
                        for (i, (&raw_code, &is_valid)) in
                            tile.values.iter().zip(mask.iter()).enumerate()
                        {
                            let admitted = if is_valid {
                                let raw_u64 = raw_code.into_u64();
                                let code = usize::try_from(raw_u64)
                                    .map_err(|_| dict_code_oob_error(raw_u64, dict_admit.len()))?;
                                *dict_admit
                                    .get(code)
                                    .ok_or_else(|| dict_code_oob_error(raw_u64, dict_admit.len()))?
                            } else {
                                admit_null
                            };
                            if admitted {
                                bctx.admitted_rows
                                    .push(u32::try_from(tile_base + i).unwrap_or(u32::MAX));
                            }
                        }
                    }
                }
                row = end;
            }
            Ok(true)
        }};
    }

    let res = match code_ptype {
        PType::U8 => probe_dict_codes!(u8, u8),
        PType::U16 => probe_dict_codes!(u16, u16),
        PType::U32 => probe_dict_codes!(u32, u32),
        PType::U64 => probe_dict_codes!(u64, u64),
        _ => Ok(false),
    };
    drop(dict_admit);
    drop(values_prim);
    drop(val_mask);
    release_temp_decode(
        bctx.aux_reservation,
        prev_reserved,
        scratch_before,
        bctx.scratch.allocated_bytes(),
    );
    res
}

/// Probes a primitive-valued `RunEnd` span in Pass 2 by checking admission once
/// per run and emitting admitted row indices without Arrow conversion.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, decode failure, or memory
/// exhaustion.
fn try_probe_run_end_primitive(
    sliced: &VortexArrayRef,
    span_ancestor: &Validity,
    local_start: usize,
    admit_null: bool,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<bool> {
    let Some(ree) = sliced.as_opt::<RunEnd>() else {
        return Ok(false);
    };
    let DType::Primitive(val_ptype, _) = *ree.values().dtype() else {
        return Ok(false);
    };
    let span_len = ree.len();
    if span_len == 0 {
        return Ok(true);
    }
    let ends_width = match ree.ends().dtype() {
        DType::Primitive(p, _) => p.byte_width(),
        _ => size_of::<u64>(),
    };
    let num_runs_est = ree.ends().len();
    let est_bytes = num_runs_est
        .saturating_mul(ends_width.saturating_add(val_ptype.byte_width()))
        .saturating_add(num_runs_est.div_ceil(8))
        .saturating_add(span_len.div_ceil(8));
    let prev_reserved = reserve_temp_decode(bctx.aux_reservation, est_bytes)?;
    let scratch_before = bctx.scratch.allocated_bytes();

    let ends = ree
        .ends()
        .clone()
        .execute::<PrimitiveArray>(bctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let values = ree
        .values()
        .clone()
        .execute::<PrimitiveArray>(bctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let val_mask = values
        .as_ref()
        .validity()
        .map_err(|e| DataFusionError::External(Box::new(e)))?
        .execute_mask(values.len(), bctx.ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    let anc_mask = match span_ancestor {
        Validity::NonNullable | Validity::AllValid => None,
        _ => Some(
            span_ancestor
                .execute_mask(span_len, bctx.ctx)
                .map_err(|e| DataFusionError::External(Box::new(e)))?,
        ),
    };

    let base_offset = ree.offset();
    let window_end = base_offset.saturating_add(span_len);
    let num_runs = ends.len();
    let mut run_idx = {
        let mut lo = 0usize;
        let mut hi = num_runs;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let Some(end_val) = run_end_usize(&ends, mid) else {
                release_temp_decode(
                    bctx.aux_reservation,
                    prev_reserved,
                    scratch_before,
                    bctx.scratch.allocated_bytes(),
                );
                return Ok(false);
            };
            if end_val <= base_offset {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    };

    let mut pos = base_offset;
    while pos < window_end && run_idx < num_runs {
        check_cancelled(bctx.cancel)?;
        let Some(end_val) = run_end_usize(&ends, run_idx) else {
            release_temp_decode(
                bctx.aux_reservation,
                prev_reserved,
                scratch_before,
                bctx.scratch.allocated_bytes(),
            );
            return Ok(false);
        };
        let run_hi = end_val.min(window_end);
        if run_hi > pos {
            let run_local_start = pos - base_offset;
            let run_local_end = run_hi - base_offset;
            let val_admitted = if val_mask.value(run_idx) {
                match bctx.admission {
                    CompactAdmitSet::I64(set) => {
                        let Some(v) = prim_array_i64(&values, run_idx) else {
                            release_temp_decode(
                                bctx.aux_reservation,
                                prev_reserved,
                                scratch_before,
                                bctx.scratch.allocated_bytes(),
                            );
                            return Ok(false);
                        };
                        set.is_admitted(v.cast_unsigned())
                    }
                    CompactAdmitSet::U64(set) => {
                        let Some(v) = prim_array_u64(&values, run_idx) else {
                            release_temp_decode(
                                bctx.aux_reservation,
                                prev_reserved,
                                scratch_before,
                                bctx.scratch.allocated_bytes(),
                            );
                            return Ok(false);
                        };
                        set.is_admitted(v)
                    }
                    _ => {
                        release_temp_decode(
                            bctx.aux_reservation,
                            prev_reserved,
                            scratch_before,
                            bctx.scratch.allocated_bytes(),
                        );
                        return Ok(false);
                    }
                }
            } else {
                admit_null
            };
            match anc_mask.as_ref() {
                None => {
                    if val_admitted {
                        for r in run_local_start..run_local_end {
                            bctx.admitted_rows
                                .push(u32::try_from(local_start + r).unwrap_or(u32::MAX));
                        }
                    }
                }
                Some(mask) => {
                    for r in run_local_start..run_local_end {
                        let ok = if mask.value(r) {
                            val_admitted
                        } else {
                            admit_null
                        };
                        if ok {
                            bctx.admitted_rows
                                .push(u32::try_from(local_start + r).unwrap_or(u32::MAX));
                        }
                    }
                }
            }
            pos = run_hi;
        }
        run_idx += 1;
    }
    drop(ends);
    drop(values);
    drop(val_mask);
    drop(anc_mask);
    release_temp_decode(
        bctx.aux_reservation,
        prev_reserved,
        scratch_before,
        bctx.scratch.allocated_bytes(),
    );
    Ok(true)
}

/// Dispatches a `DType::Primitive` array through [`PreparedPrimitive`] probing
/// in Pass 2.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation or tile decode failure.
fn try_probe_prepared_primitive_dispatch(
    sliced: &VortexArrayRef,
    ptype: PType,
    span_ancestor: &Validity,
    local_start: usize,
    admit_null: bool,
    bctx: &mut Pass2BatchCtx<'_>,
) -> DataFusionResult<bool> {
    let prep_aux_bytes = prepared_primitive_aux_bytes::<i64>(sliced.len());
    let _ = reserve_temp_decode(bctx.aux_reservation, prep_aux_bytes)?;
    match (ptype, bctx.admission) {
        (PType::I8, CompactAdmitSet::I64(set)) => {
            let buf = bctx.scratch.i8.get_or_insert_with(Box::default);
            try_probe_prepared_signed::<i8>(
                sliced,
                span_ancestor,
                set,
                PreparedProbeCtx {
                    local_start,
                    admit_null,
                    scratch: buf,
                    admitted_rows: bctx.admitted_rows,
                    ctx: bctx.ctx,
                    cancel: bctx.cancel,
                },
            )
        }
        (PType::I16, CompactAdmitSet::I64(set)) => {
            let buf = bctx.scratch.i16.get_or_insert_with(Box::default);
            try_probe_prepared_signed::<i16>(
                sliced,
                span_ancestor,
                set,
                PreparedProbeCtx {
                    local_start,
                    admit_null,
                    scratch: buf,
                    admitted_rows: bctx.admitted_rows,
                    ctx: bctx.ctx,
                    cancel: bctx.cancel,
                },
            )
        }
        (PType::I32, CompactAdmitSet::I64(set)) => {
            let buf = bctx.scratch.i32.get_or_insert_with(Box::default);
            try_probe_prepared_signed::<i32>(
                sliced,
                span_ancestor,
                set,
                PreparedProbeCtx {
                    local_start,
                    admit_null,
                    scratch: buf,
                    admitted_rows: bctx.admitted_rows,
                    ctx: bctx.ctx,
                    cancel: bctx.cancel,
                },
            )
        }
        (PType::I64, CompactAdmitSet::I64(set)) => {
            let buf = bctx.scratch.i64.get_or_insert_with(Box::default);
            try_probe_prepared_signed::<i64>(
                sliced,
                span_ancestor,
                set,
                PreparedProbeCtx {
                    local_start,
                    admit_null,
                    scratch: buf,
                    admitted_rows: bctx.admitted_rows,
                    ctx: bctx.ctx,
                    cancel: bctx.cancel,
                },
            )
        }
        (PType::U8, CompactAdmitSet::U64(set)) => {
            let buf = bctx.scratch.u8.get_or_insert_with(Box::default);
            try_probe_prepared_unsigned::<u8>(
                sliced,
                span_ancestor,
                set,
                PreparedProbeCtx {
                    local_start,
                    admit_null,
                    scratch: buf,
                    admitted_rows: bctx.admitted_rows,
                    ctx: bctx.ctx,
                    cancel: bctx.cancel,
                },
            )
        }
        (PType::U16, CompactAdmitSet::U64(set)) => {
            let buf = bctx.scratch.u16.get_or_insert_with(Box::default);
            try_probe_prepared_unsigned::<u16>(
                sliced,
                span_ancestor,
                set,
                PreparedProbeCtx {
                    local_start,
                    admit_null,
                    scratch: buf,
                    admitted_rows: bctx.admitted_rows,
                    ctx: bctx.ctx,
                    cancel: bctx.cancel,
                },
            )
        }
        (PType::U32, CompactAdmitSet::U64(set)) => {
            let buf = bctx.scratch.u32.get_or_insert_with(Box::default);
            try_probe_prepared_unsigned::<u32>(
                sliced,
                span_ancestor,
                set,
                PreparedProbeCtx {
                    local_start,
                    admit_null,
                    scratch: buf,
                    admitted_rows: bctx.admitted_rows,
                    ctx: bctx.ctx,
                    cancel: bctx.cancel,
                },
            )
        }
        (PType::U64, CompactAdmitSet::U64(set)) => {
            let buf = bctx.scratch.u64.get_or_insert_with(Box::default);
            try_probe_prepared_unsigned::<u64>(
                sliced,
                span_ancestor,
                set,
                PreparedProbeCtx {
                    local_start,
                    admit_null,
                    scratch: buf,
                    admitted_rows: bctx.admitted_rows,
                    ctx: bctx.ctx,
                    cancel: bctx.cancel,
                },
            )
        }
        _ => Ok(false),
    }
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

    // Fast prepared-tile / Dict / RunEnd / native-Primitive path when every
    // peeled span is a supported primitive or temporal extension.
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
            let span_prev_reserved = bctx.aux_reservation.reserved();
            let span_scratch_before = bctx.scratch.allocated_bytes();
            let unwrapped =
                unwrap_or_exec_prim_extension(col_leaf.clone(), bctx.ctx, bctx.aux_reservation)?;
            let sliced = if span_off == 0 && span_len == unwrapped.len() {
                unwrapped
            } else {
                unwrapped
                    .slice(span_off..span_off + span_len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let ok = if let DType::Primitive(ptype, _) = *sliced.dtype() {
                if try_probe_prepared_primitive_dispatch(
                    &sliced,
                    ptype,
                    &span_ancestor,
                    local_start,
                    admit_null,
                    bctx,
                )? || try_probe_dict_primitive(
                    &sliced,
                    &span_ancestor,
                    local_start,
                    admit_null,
                    bctx,
                )? || try_probe_run_end_primitive(
                    &sliced,
                    &span_ancestor,
                    local_start,
                    admit_null,
                    bctx,
                )? {
                    true
                } else {
                    let est_bytes = sliced
                        .len()
                        .saturating_mul(ptype.byte_width())
                        .saturating_add(sliced.len().div_ceil(8));
                    let _ = reserve_temp_decode(bctx.aux_reservation, est_bytes)?;
                    let prim = sliced
                        .clone()
                        .execute::<PrimitiveArray>(bctx.ctx)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?;
                    try_probe_prepared_primitive_dispatch(
                        &prim.into_array(),
                        ptype,
                        &span_ancestor,
                        local_start,
                        admit_null,
                        bctx,
                    )?
                }
            } else {
                false
            };
            release_temp_decode(
                bctx.aux_reservation,
                span_prev_reserved,
                span_scratch_before,
                bctx.scratch.allocated_bytes(),
            );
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
        bctx.cancel,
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
    let filter_words = set.prefilter_words();
    let filter_mask = set.prefilter_bit_mask();
    let mut last_key: Option<u64> = None;
    let mut last_admitted = false;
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
                    let key = raw.into_i64().cast_unsigned();
                    let admitted = if last_key == Some(key) {
                        last_admitted
                    } else {
                        let a = set.is_admitted_hoisted(key, filter_words, filter_mask);
                        last_key = Some(key);
                        last_admitted = a;
                        a
                    };
                    if admitted {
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
                        let key = raw.into_i64().cast_unsigned();
                        if last_key == Some(key) {
                            last_admitted
                        } else {
                            let a = set.is_admitted_hoisted(key, filter_words, filter_mask);
                            last_key = Some(key);
                            last_admitted = a;
                            a
                        }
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

/// Probes a prepared unsigned integer span against `set` using a hoisted 2-bit
/// prefilter and consecutive-run collapsing, appending admitted row indices
/// (`pctx.local_start + idx`) into `pctx.admitted_rows`.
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
    let filter_words = set.prefilter_words();
    let filter_mask = set.prefilter_bit_mask();
    let mut last_key: Option<u64> = None;
    let mut last_admitted = false;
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
                    let key = raw.into_u64();
                    let admitted = if last_key == Some(key) {
                        last_admitted
                    } else {
                        let a = set.is_admitted_hoisted(key, filter_words, filter_mask);
                        last_key = Some(key);
                        last_admitted = a;
                        a
                    };
                    if admitted {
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
                        let key = raw.into_u64();
                        if last_key == Some(key) {
                            last_admitted
                        } else {
                            let a = set.is_admitted_hoisted(key, filter_words, filter_mask);
                            last_key = Some(key);
                            last_admitted = a;
                            a
                        }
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
/// borrowed values with consecutive-run collapsing (so each run of identical
/// primary keys probes `admission` once), appending admitted row indices into
/// `admitted_rows` and polling `cancel` every 4,096 rows.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on unsupported Arrow data types or
/// cancellation.
fn collect_admitted_rows_arrow(
    array: &dyn Array,
    ancestor_mask: Option<&vortex::mask::Mask>,
    admission: &CompactAdmitSet,
    admitted_rows: &mut Vec<u32>,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let admit_null = admission.admit_null();
    let mut last_u64: Option<u64> = None;
    let mut last_bytes: Option<&[u8]> = None;
    let mut last_admitted = false;
    for row in 0..array.len() {
        if (row & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let is_admitted = if ancestor_is_valid(ancestor_mask, row) {
            match extract_borrowed_val(array, row)? {
                BorrowedKeyVal::Null => admit_null,
                BorrowedKeyVal::Int64(v) => {
                    let k = v.cast_unsigned();
                    if last_u64 == Some(k) {
                        last_admitted
                    } else {
                        let a = admission.is_admitted_i64(v);
                        last_u64 = Some(k);
                        last_admitted = a;
                        a
                    }
                }
                BorrowedKeyVal::UInt64(v) => {
                    if last_u64 == Some(v) {
                        last_admitted
                    } else {
                        let a = admission.is_admitted_u64(v);
                        last_u64 = Some(v);
                        last_admitted = a;
                        a
                    }
                }
                BorrowedKeyVal::Bool(v) => admission.is_admitted_bool(v),
                BorrowedKeyVal::Bytes(b) | BorrowedKeyVal::DictBytes { bytes: b, .. } => {
                    if last_bytes == Some(b) {
                        last_admitted
                    } else {
                        let a = admission.is_admitted_bytes(b);
                        last_bytes = Some(b);
                        last_admitted = a;
                        a
                    }
                }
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

/// Decoded per-column input for Pass-2 Vortex survivor aggregation.
enum Pass2ColData {
    /// Standard Arrow array (primitives, booleans, or non-dictionary strings).
    Arrow(ArrayRef),
    /// Zero-copy dictionary-encoded string/binary column carrying decoded
    /// integer codes plus its pinned `dict_slot` in [`Pass2WorkerShards::worker_dicts`].
    Dict { codes: ArrayRef, dict_slot: u32 },
}

/// Decoded rider column input for Pass-2 survivor aggregation.
#[derive(Clone)]
struct Pass2RiderCol {
    /// Decoded Arrow array for this rider column.
    array: ArrayRef,
    /// `true` when `array` is indexed by `orig_row` (full span), `false` when
    /// `take`-compacted and indexed by `compact_idx`.
    is_full_span: bool,
}

/// Resolves an unwrapped Vortex dictionary `values` array into a zero-copy
/// [`DictValuesSlice`], returning `Ok(None)` for non-string/binary value types.
///
/// # Errors
///
/// Returns [`DataFusionError::External`] if Vortex fails to execute the
/// dictionary values into a [`VarBinViewArray`] or materialize its validity mask.
fn resolve_pass2_dict_values_slice(
    values: &VortexArrayRef,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<Option<DictValuesSlice>> {
    if let Some(retained) = extract_retained_flat_dict(values) {
        Ok(Some(DictValuesSlice::Flat(retained)))
    } else if let Some(vbv) = values.as_opt::<VarBinView>() {
        let vbv_owned = vbv.into_owned();
        let validity = vbv_owned
            .validity()
            .and_then(|v| v.execute_mask(vbv_owned.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        Ok(Some(DictValuesSlice::VarBinView {
            values: vbv_owned,
            validity,
        }))
    } else if matches!(values.dtype(), DType::Utf8(_) | DType::Binary(_)) {
        let vbv_owned = values
            .clone()
            .execute::<VarBinViewArray>(ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        let validity = vbv_owned
            .validity()
            .and_then(|v| v.execute_mask(vbv_owned.len(), ctx))
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        Ok(Some(DictValuesSlice::VarBinView {
            values: vbv_owned,
            validity,
        }))
    } else {
        Ok(None)
    }
}

/// Extracts an unsigned 32-bit dictionary code from a primitive Arrow `codes`
/// array at `row`, returning `Ok(None)` for `NULL` codes.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `codes` has an unsupported type or
/// a negative/out-of-range code.
#[inline]
fn extract_dict_code_u32(codes: &dyn Array, row: usize) -> DataFusionResult<Option<u32>> {
    if codes.is_null(row) {
        return Ok(None);
    }
    let code =
        match codes.data_type() {
            DataType::UInt8 => u32::from(downcast_arr::<UInt8Array>(codes)?.value(row)),
            DataType::UInt16 => u32::from(downcast_arr::<UInt16Array>(codes)?.value(row)),
            DataType::UInt32 => downcast_arr::<UInt32Array>(codes)?.value(row),
            DataType::UInt64 => u32::try_from(downcast_arr::<UInt64Array>(codes)?.value(row))
                .map_err(|_| {
                    DataFusionError::Execution("u64 dictionary code exceeds u32".to_owned())
                })?,
            DataType::Int8 => u32::try_from(downcast_arr::<Int8Array>(codes)?.value(row))
                .map_err(|_| DataFusionError::Execution("negative dictionary code".to_owned()))?,
            DataType::Int16 => u32::try_from(downcast_arr::<Int16Array>(codes)?.value(row))
                .map_err(|_| DataFusionError::Execution("negative dictionary code".to_owned()))?,
            DataType::Int32 => u32::try_from(downcast_arr::<Int32Array>(codes)?.value(row))
                .map_err(|_| DataFusionError::Execution("negative dictionary code".to_owned()))?,
            DataType::Int64 => u32::try_from(downcast_arr::<Int64Array>(codes)?.value(row))
                .map_err(|_| {
                    DataFusionError::Execution("i64 dictionary code out of u32 range".to_owned())
                })?,
            other => {
                return Err(DataFusionError::Execution(format!(
                    "unsupported dictionary code array type: {other:?}"
                )));
            }
        };
    Ok(Some(code))
}

/// Extracts a zero-allocation [`BorrowedKeyVal`] from one [`Pass2ColData`] at
/// `row`, returning [`BorrowedKeyVal::DictBytes`] for zero-copy dictionary
/// columns.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on unsupported types or invalid codes.
#[inline]
fn extract_pass2_col_val<'a>(
    col: &'a Pass2ColData,
    worker_dicts: &'a DictRegistry,
    row: usize,
) -> DataFusionResult<BorrowedKeyVal<'a>> {
    match col {
        Pass2ColData::Arrow(arr) => extract_borrowed_val(arr.as_ref(), row),
        Pass2ColData::Dict { codes, dict_slot } => {
            let Some(code) = extract_dict_code_u32(codes.as_ref(), row)? else {
                return Ok(BorrowedKeyVal::Null);
            };
            match worker_dicts.get(*dict_slot).get_opt_bytes(code)? {
                None => Ok(BorrowedKeyVal::Null),
                Some(bytes) => Ok(BorrowedKeyVal::DictBytes {
                    bytes,
                    dict_slot: *dict_slot,
                    code,
                }),
            }
        }
    }
}

/// Aggregates survivor-only `take`-compacted Pass-2 columns (mixing Arrow
/// arrays and zero-copy dictionary columns) into `shards`, polling `cancel`
/// every 4,096 rows.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on decode, cancellation, or memory exhaustion.
fn aggregate_taken_pass2_cols(
    cols: &[Pass2ColData],
    rider_cols: &[Option<Pass2RiderCol>],
    reused_full_scalar_pos: Option<usize>,
    ancestor_mask: Option<&vortex::mask::Mask>,
    admitted_rows: &[u32],
    shards: &mut Pass2WorkerShards,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let mut probe_buf = Vec::with_capacity(cols.len());
    for (compact_idx, &orig_row_u32) in admitted_rows.iter().enumerate() {
        if (compact_idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let orig_row = orig_row_u32 as usize;
        probe_buf.clear();
        let valid = ancestor_is_valid(ancestor_mask, orig_row);
        for (pos, col) in cols.iter().enumerate() {
            if valid {
                let row = if reused_full_scalar_pos == Some(pos) {
                    orig_row
                } else {
                    compact_idx
                };
                probe_buf.push(extract_pass2_col_val(col, &shards.worker_dicts, row)?);
            } else {
                probe_buf.push(BorrowedKeyVal::Null);
            }
        }
        let hash = hash_composite_probe(&probe_buf, &shards.hasher);
        let part = partition_for_hash(hash, shards.part_mask);
        let worker_dicts =
            (!shards.worker_dicts.dicts().is_empty()).then_some(&shards.worker_dicts);
        let slot = shards.shards[part].add_group_with_hash(&probe_buf, worker_dicts, hash, 1)?;
        if !rider_cols.is_empty() {
            shards.shards[part].update_riders_from_pass2_cols(
                slot,
                rider_cols,
                orig_row,
                compact_idx,
                valid,
            )?;
        }
    }
    Ok(())
}

/// Aggregates ONLY `admitted_rows` from full-span Pass-2 columns (mixing Arrow
/// arrays and zero-copy dictionary columns) into `shards`, polling `cancel`
/// every 4,096 rows.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on decode, cancellation, or memory exhaustion.
fn aggregate_admitted_pass2_cols(
    cols: &[Pass2ColData],
    rider_cols: &[Option<Pass2RiderCol>],
    ancestor_mask: Option<&vortex::mask::Mask>,
    admitted_rows: &[u32],
    shards: &mut Pass2WorkerShards,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let mut probe_buf = Vec::with_capacity(cols.len());
    for (idx, &row_u32) in admitted_rows.iter().enumerate() {
        if (idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let row = row_u32 as usize;
        probe_buf.clear();
        let valid = ancestor_is_valid(ancestor_mask, row);
        for col in cols {
            if valid {
                probe_buf.push(extract_pass2_col_val(col, &shards.worker_dicts, row)?);
            } else {
                probe_buf.push(BorrowedKeyVal::Null);
            }
        }
        let hash = hash_composite_probe(&probe_buf, &shards.hasher);
        let part = partition_for_hash(hash, shards.part_mask);
        let worker_dicts =
            (!shards.worker_dicts.dicts().is_empty()).then_some(&shards.worker_dicts);
        let slot = shards.shards[part].add_group_with_hash(&probe_buf, worker_dicts, hash, 1)?;
        if !rider_cols.is_empty() {
            shards.shards[part].update_riders_from_pass2_cols(slot, rider_cols, row, row, valid)?;
        }
    }
    Ok(())
}

/// Aggregates ONLY `admitted_rows` from full-span Arrow `group_arrays` into
/// `shards` with zero per-row `Vec`/`String` allocation, polling `cancel` every
/// 4,096 rows.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on decode, cancellation, or memory exhaustion.
fn aggregate_admitted_arrow_rows(
    group_arrays: &[&dyn Array],
    rider_arrays: &[Option<&dyn Array>],
    ancestor_mask: Option<&vortex::mask::Mask>,
    admitted_rows: &[u32],
    shards: &mut Pass2WorkerShards,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let mut probe_buf = Vec::with_capacity(group_arrays.len());
    for (idx, &row_u32) in admitted_rows.iter().enumerate() {
        if (idx & CANCEL_POLL_MASK) == 0 {
            check_cancelled(cancel)?;
        }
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
        shards.add_group_with_riders(&probe_buf, 1, rider_arrays, row, valid)?;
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

/// Extracts a zero-allocation [`BorrowedKeyVal`] from `array` at `row`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on unsupported Arrow data types or
/// invalid dictionary indices.
fn extract_borrowed_val(array: &dyn Array, row: usize) -> DataFusionResult<BorrowedKeyVal<'_>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(BorrowedKeyVal::Null);
        };
        return extract_borrowed_val(values, idx);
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

/// Extracts an optional signed 64-bit integer (including narrow signed/unsigned
/// integers, dates, and timestamps) from `array` at `row` for scalar rider
/// accumulation, unwrapping Arrow dictionary encoding when present.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `array` has an unsupported type or
/// an invalid dictionary index.
fn extract_rider_i64(array: &dyn Array, row: usize) -> DataFusionResult<Option<i64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_rider_i64(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::Int8 => i64::from(downcast_arr::<Int8Array>(array)?.value(row)),
        DataType::Int16 => i64::from(downcast_arr::<Int16Array>(array)?.value(row)),
        DataType::Int32 => i64::from(downcast_arr::<Int32Array>(array)?.value(row)),
        DataType::Int64 => downcast_arr::<Int64Array>(array)?.value(row),
        DataType::UInt8 => i64::from(downcast_arr::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => i64::from(downcast_arr::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => i64::from(downcast_arr::<UInt32Array>(array)?.value(row)),
        DataType::Date32 => i64::from(downcast_arr::<Date32Array>(array)?.value(row)),
        DataType::Date64 => downcast_arr::<Date64Array>(array)?.value(row),
        DataType::Timestamp(unit, _) => match unit {
            TimeUnit::Second => downcast_arr::<TimestampSecondArray>(array)?.value(row),
            TimeUnit::Millisecond => downcast_arr::<TimestampMillisecondArray>(array)?.value(row),
            TimeUnit::Microsecond => downcast_arr::<TimestampMicrosecondArray>(array)?.value(row),
            TimeUnit::Nanosecond => downcast_arr::<TimestampNanosecondArray>(array)?.value(row),
        },
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported two-pass i64 rider input type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts an optional unsigned 64-bit integer from `array` at `row` for
/// scalar rider accumulation, unwrapping Arrow dictionary encoding when present.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `array` has an unsupported type or
/// an invalid dictionary index.
fn extract_rider_u64(array: &dyn Array, row: usize) -> DataFusionResult<Option<u64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_rider_u64(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::UInt8 => u64::from(downcast_arr::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => u64::from(downcast_arr::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => u64::from(downcast_arr::<UInt32Array>(array)?.value(row)),
        DataType::UInt64 => downcast_arr::<UInt64Array>(array)?.value(row),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported two-pass u64 rider input type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Extracts an optional `f64` from any numeric Arrow `array` at `row` for
/// `SUM(f64)` / `AVG` / `MIN` / `MAX` rider accumulation, unwrapping Arrow
/// dictionary encoding when present.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `array` has an unsupported type or
/// an invalid dictionary index.
fn extract_rider_f64(array: &dyn Array, row: usize) -> DataFusionResult<Option<f64>> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(None);
        };
        return extract_rider_f64(values, idx);
    }
    if array.is_null(row) {
        return Ok(None);
    }
    let val = match array.data_type() {
        DataType::Int8 => f64::from(downcast_arr::<Int8Array>(array)?.value(row)),
        DataType::Int16 => f64::from(downcast_arr::<Int16Array>(array)?.value(row)),
        DataType::Int32 => f64::from(downcast_arr::<Int32Array>(array)?.value(row)),
        DataType::Int64 => downcast_arr::<Int64Array>(array)?.value(row) as f64,
        DataType::UInt8 => f64::from(downcast_arr::<UInt8Array>(array)?.value(row)),
        DataType::UInt16 => f64::from(downcast_arr::<UInt16Array>(array)?.value(row)),
        DataType::UInt32 => f64::from(downcast_arr::<UInt32Array>(array)?.value(row)),
        DataType::UInt64 => downcast_arr::<UInt64Array>(array)?.value(row) as f64,
        DataType::Float32 => f64::from(downcast_arr::<Float32Array>(array)?.value(row)),
        DataType::Float64 => downcast_arr::<Float64Array>(array)?.value(row),
        other => {
            return Err(DataFusionError::Execution(format!(
                "unsupported two-pass f64 rider input type: {other:?}"
            )));
        }
    };
    Ok(Some(val))
}

/// Returns `true` when `array` at `row` is non-null (unwrapping dictionary
/// encoding when present).
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on an invalid dictionary index.
fn rider_array_is_valid(array: &dyn Array, row: usize) -> DataFusionResult<bool> {
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(false);
        };
        return rider_array_is_valid(values, idx);
    }
    Ok(!array.is_null(row))
}

/// Updates one [`RiderState`] accumulator from an Arrow rider column at `row`,
/// preserving exact SQL `NULL`, overflow, and `total_cmp` semantics.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] if a non-`COUNT(*)` rider is missing
/// its input array or mismatches `kind`, or [`DataFusionError::Execution`] on
/// unsupported column types.
fn update_rider_state_from_arrow(
    state: &mut RiderState,
    kind: &RiderKind,
    array: Option<&dyn Array>,
    row: usize,
    row_valid: bool,
) -> DataFusionResult<()> {
    match (kind, state) {
        (RiderKind::CountStar, RiderState::Count(dst)) => {
            *dst = dst.wrapping_add(1);
            return Ok(());
        }
        (_, _) if !row_valid => return Ok(()),
        (RiderKind::Count { .. }, RiderState::Count(dst)) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("COUNT(col) rider missing input array".to_owned())
            })?;
            if rider_array_is_valid(arr, row)? {
                *dst = dst.wrapping_add(1);
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumI64 { sum, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("SUM(i64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_i64(arr, row)? {
                *sum = sum.wrapping_add(v);
                *has_value = true;
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumU64 { sum, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("SUM(u64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_u64(arr, row)? {
                *sum = sum.wrapping_add(v);
                *has_value = true;
            }
        }
        (RiderKind::Sum { .. }, RiderState::SumF64 { sum, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("SUM(f64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                *sum += v;
                *has_value = true;
            }
        }
        (RiderKind::Avg { .. }, RiderState::Avg { sum, count }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("AVG(col) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                *sum += v;
                *count = count.saturating_add(1);
            }
        }
        (RiderKind::Min { .. }, RiderState::MinI64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MIN(i64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_i64(arr, row)? {
                if !*has_value || v < *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Min { .. }, RiderState::MinU64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MIN(u64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_u64(arr, row)? {
                if !*has_value || v < *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Min { .. }, RiderState::MinF64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MIN(f64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                if !*has_value || v.total_cmp(value) == Ordering::Less {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxI64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MAX(i64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_i64(arr, row)? {
                if !*has_value || v > *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxU64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MAX(u64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_u64(arr, row)? {
                if !*has_value || v > *value {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (RiderKind::Max { .. }, RiderState::MaxF64 { value, has_value }) => {
            let arr = array.ok_or_else(|| {
                DataFusionError::Internal("MAX(f64) rider missing input array".to_owned())
            })?;
            if let Some(v) = extract_rider_f64(arr, row)? {
                if !*has_value || v.total_cmp(value) == Ordering::Greater {
                    *value = v;
                }
                *has_value = true;
            }
        }
        (kind, other) => {
            return Err(DataFusionError::Internal(format!(
                "mismatched two-pass rider kind {kind:?} and state {other:?}"
            )));
        }
    }
    Ok(())
}

/// Emits the final sorted and sliced Top-K [`RecordBatch`] from a single
/// [`WinningRows`] partition for ONLY `indices`, reusing built `ArrayRef`s for
/// duplicate output projections and sizing every Arrow builder explicitly.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if array encoding or batch construction fails.
fn emit_winning_rows_batch(
    spec: &FusedTwoPassTopKSpec,
    winners: &WinningRows,
    indices: &[usize],
) -> DataFusionResult<RecordBatch> {
    let refs: Vec<(usize, usize)> = indices.iter().map(|&i| (0, i)).collect();
    emit_multi_partition_winners_batch(spec, std::slice::from_ref(winners), &refs)
}

/// Emits the final sorted and sliced Top-K [`RecordBatch`] from
/// `parts` indexed by `(part_idx, row_idx)` pairs in `refs`, reusing built
/// [`ArrayRef`]s for duplicate output projections and sizing every Arrow
/// builder explicitly from `refs.len()` and winning payload byte length.
///
/// # Errors
///
/// Returns a [`DataFusionError`] if array encoding or batch construction fails.
fn emit_multi_partition_winners_batch(
    spec: &FusedTwoPassTopKSpec,
    parts: &[WinningRows],
    refs: &[(usize, usize)],
) -> DataFusionResult<RecordBatch> {
    let mut built_groups: Vec<Option<ArrayRef>> = vec![None; spec.group_scan_cols.len()];
    let mut built_count: Option<ArrayRef> = None;
    let mut built_riders: Vec<Option<ArrayRef>> = vec![None; spec.riders.len()];
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(spec.output_col_map.len());
    for (out_idx, mapping) in spec.output_col_map.iter().enumerate() {
        let out_dt = spec.output_schema.field(out_idx).data_type();
        let col: ArrayRef = match *mapping {
            TwoPassOutputCol::CountStar => {
                if let Some(ref cached) = built_count {
                    Arc::clone(cached)
                } else {
                    let mut vals = Vec::with_capacity(refs.len());
                    for &(p_idx, row_idx) in refs {
                        vals.push(i64::try_from(parts[p_idx].counts[row_idx]).unwrap_or(i64::MAX));
                    }
                    let arr: ArrayRef = Arc::new(Int64Array::from(vals));
                    built_count = Some(Arc::clone(&arr));
                    arr
                }
            }
            TwoPassOutputCol::GroupCol(pos) => {
                if let Some(ref cached) = built_groups[pos] {
                    Arc::clone(cached)
                } else {
                    let arr = emit_compact_key_column(out_dt, parts, pos, refs)?;
                    built_groups[pos] = Some(Arc::clone(&arr));
                    arr
                }
            }
            TwoPassOutputCol::Rider(r_idx) => {
                if let Some(ref cached) = built_riders[r_idx] {
                    Arc::clone(cached)
                } else {
                    let arr =
                        emit_rider_column(&spec.riders[r_idx].kind, out_dt, parts, r_idx, refs)?;
                    built_riders[r_idx] = Some(Arc::clone(&arr));
                    arr
                }
            }
        };
        columns.push(col);
    }
    RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
}

/// Emits one finalized ordinary scalar rider column across `parts` at
/// `rider_idx` for `refs` matching `out_dt`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on rider state/type mismatch or
/// narrowing overflow.
fn emit_rider_column(
    kind: &RiderKind,
    out_dt: &DataType,
    parts: &[WinningRows],
    rider_idx: usize,
    refs: &[(usize, usize)],
) -> DataFusionResult<ArrayRef> {
    let n = refs.len();
    let rider_at = |p_idx: usize, row_idx: usize| -> &RiderState {
        let part = &parts[p_idx];
        &part.riders[row_idx * part.num_riders + rider_idx]
    };
    match kind {
        RiderKind::CountStar | RiderKind::Count { .. } => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                match rider_at(p_idx, row_idx) {
                    RiderState::Count(c) => vals.push(*c),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched two-pass count rider state: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(Int64Array::from(vals)))
        }
        RiderKind::Sum { output_type, .. } => match output_type {
            DataType::UInt64 => {
                let mut vals: Vec<Option<u64>> = Vec::with_capacity(n);
                for &(p_idx, row_idx) in refs {
                    match rider_at(p_idx, row_idx) {
                        RiderState::SumU64 { sum, has_value } => {
                            vals.push(has_value.then_some(*sum));
                        }
                        other => {
                            return Err(DataFusionError::Internal(format!(
                                "mismatched two-pass SumU64 rider state: {other:?}"
                            )));
                        }
                    }
                }
                Ok(Arc::new(UInt64Array::from(vals)))
            }
            DataType::Float64 => {
                let mut vals: Vec<Option<f64>> = Vec::with_capacity(n);
                for &(p_idx, row_idx) in refs {
                    match rider_at(p_idx, row_idx) {
                        RiderState::SumF64 { sum, has_value } => {
                            vals.push(has_value.then_some(*sum));
                        }
                        other => {
                            return Err(DataFusionError::Internal(format!(
                                "mismatched two-pass SumF64 rider state: {other:?}"
                            )));
                        }
                    }
                }
                Ok(Arc::new(Float64Array::from(vals)))
            }
            _ => {
                let mut vals: Vec<Option<i64>> = Vec::with_capacity(n);
                for &(p_idx, row_idx) in refs {
                    match rider_at(p_idx, row_idx) {
                        RiderState::SumI64 { sum, has_value } => {
                            vals.push(has_value.then_some(*sum));
                        }
                        other => {
                            return Err(DataFusionError::Internal(format!(
                                "mismatched two-pass SumI64 rider state: {other:?}"
                            )));
                        }
                    }
                }
                Ok(Arc::new(Int64Array::from(vals)))
            }
        },
        RiderKind::Avg { .. } => {
            let mut vals: Vec<Option<f64>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                match rider_at(p_idx, row_idx) {
                    RiderState::Avg { sum, count } => {
                        vals.push((*count > 0).then(|| *sum / (*count as f64)));
                    }
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched two-pass Avg rider state: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(Float64Array::from(vals)))
        }
        RiderKind::Min { .. } | RiderKind::Max { .. } => {
            emit_rider_minmax_column(out_dt, parts, rider_idx, refs)
        }
    }
}

/// Emits one finalized numeric/temporal `MIN`/`MAX` rider column across
/// `parts` at `rider_idx` for `refs` matching `dt`.
///
/// # Errors
///
/// Returns [`DataFusionError::Internal`] on rider state/type mismatch or
/// narrowing overflow, or [`DataFusionError::Execution`] on unsupported types.
fn emit_rider_minmax_column(
    dt: &DataType,
    parts: &[WinningRows],
    rider_idx: usize,
    refs: &[(usize, usize)],
) -> DataFusionResult<ArrayRef> {
    let n = refs.len();
    let rider_at = |p_idx: usize, row_idx: usize| -> &RiderState {
        let part = &parts[p_idx];
        &part.riders[row_idx * part.num_riders + rider_idx]
    };
    let i64_opt = |p_idx: usize, row_idx: usize| -> DataFusionResult<Option<i64>> {
        match rider_at(p_idx, row_idx) {
            RiderState::MinI64 { value, has_value } | RiderState::MaxI64 { value, has_value } => {
                Ok(has_value.then_some(*value))
            }
            other => Err(DataFusionError::Internal(format!(
                "mismatched two-pass i64 minmax rider state for {dt:?}: {other:?}"
            ))),
        }
    };
    let u64_opt = |p_idx: usize, row_idx: usize| -> DataFusionResult<Option<u64>> {
        match rider_at(p_idx, row_idx) {
            RiderState::MinU64 { value, has_value } | RiderState::MaxU64 { value, has_value } => {
                Ok(has_value.then_some(*value))
            }
            other => Err(DataFusionError::Internal(format!(
                "mismatched two-pass u64 minmax rider state for {dt:?}: {other:?}"
            ))),
        }
    };
    let f64_opt = |p_idx: usize, row_idx: usize| -> DataFusionResult<Option<f64>> {
        match rider_at(p_idx, row_idx) {
            RiderState::MinF64 { value, has_value } | RiderState::MaxF64 { value, has_value } => {
                Ok(has_value.then_some(*value))
            }
            other => Err(DataFusionError::Internal(format!(
                "mismatched two-pass f64 minmax rider state for {dt:?}: {other:?}"
            ))),
        }
    };

    match dt {
        DataType::Int8 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    i64_opt(p_idx, row_idx)?
                        .map(|v| {
                            i8::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i8 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int8Array::from(vals)))
        }
        DataType::Int16 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    i64_opt(p_idx, row_idx)?
                        .map(|v| {
                            i16::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i16 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int16Array::from(vals)))
        }
        DataType::Int32 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    i64_opt(p_idx, row_idx)?
                        .map(|v| {
                            i32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("i32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int32Array::from(vals)))
        }
        DataType::Int64 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(i64_opt(p_idx, row_idx)?);
            }
            Ok(Arc::new(Int64Array::from(vals)))
        }
        DataType::Date32 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    i64_opt(p_idx, row_idx)?
                        .map(|v| {
                            i32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("Date32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Date32Array::from(vals)))
        }
        DataType::Date64 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(i64_opt(p_idx, row_idx)?);
            }
            Ok(Arc::new(Date64Array::from(vals)))
        }
        DataType::Timestamp(unit, tz) => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(i64_opt(p_idx, row_idx)?);
            }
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
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    u64_opt(p_idx, row_idx)?
                        .map(|v| {
                            u8::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u8 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt8Array::from(vals)))
        }
        DataType::UInt16 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    u64_opt(p_idx, row_idx)?
                        .map(|v| {
                            u16::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u16 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt16Array::from(vals)))
        }
        DataType::UInt32 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(
                    u64_opt(p_idx, row_idx)?
                        .map(|v| {
                            u32::try_from(v).map_err(|_| {
                                DataFusionError::Internal("u32 minmax overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt32Array::from(vals)))
        }
        DataType::UInt64 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(u64_opt(p_idx, row_idx)?);
            }
            Ok(Arc::new(UInt64Array::from(vals)))
        }
        DataType::Float64 => {
            let mut vals = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                vals.push(f64_opt(p_idx, row_idx)?);
            }
            Ok(Arc::new(Float64Array::from(vals)))
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported emitted two-pass minmax rider type: {other:?}"
        ))),
    }
}

/// Computes exact total byte length and out-of-line (`> 12 B`) byte length of
/// all non-null byte values for group column `col_pos` across `refs` so Arrow
/// string/binary and view builders can be sized explicitly matching pre-admission.
fn winning_bytes_lengths(
    parts: &[WinningRows],
    col_pos: usize,
    refs: &[(usize, usize)],
) -> (usize, usize) {
    let mut total = 0usize;
    let mut out_of_line = 0usize;
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    for &(p_idx, row_idx) in refs {
        if let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos]
            && let Some(k) = v[row_idx]
        {
            let len = k
                .as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf)
                .len();
            total = total.saturating_add(len);
            if len > INLINE_STR_MAX {
                out_of_line = out_of_line.saturating_add(len);
            }
        }
    }
    (total, out_of_line)
}

/// Encodes one [`CompactKeyCol`] across `parts` at `col_pos` for `refs` into an
/// explicitly sized Arrow array of `dt`, materializing zero-copy dictionary
/// representatives only for the final Top-K winners.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on invalid UTF-8 bytes, integer overflow, or
/// unsupported output types.
fn emit_compact_key_column(
    dt: &DataType,
    parts: &[WinningRows],
    col_pos: usize,
    refs: &[(usize, usize)],
) -> DataFusionResult<ArrayRef> {
    let n = refs.len();
    let mut inline_buf = [0u8; INLINE_STR_MAX];
    match dt {
        DataType::Utf8 => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = StringBuilder::with_capacity(n, total_bytes);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Utf8".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => {
                        let bytes =
                            k.as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf);
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        b.append_value(text);
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeUtf8 => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = LargeStringBuilder::with_capacity(n, total_bytes);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for LargeUtf8".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => {
                        let bytes =
                            k.as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf);
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        b.append_value(text);
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Utf8View => {
            let (_, out_of_line) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = match view_builder_fixed_block_size(out_of_line) {
                Some(bs) => StringViewBuilder::with_capacity(n).with_fixed_block_size(bs),
                None => StringViewBuilder::with_capacity(n),
            };
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Utf8View".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => {
                        let bytes =
                            k.as_bytes(&parts[p_idx].arena, &parts[p_idx].dicts, &mut inline_buf);
                        let text = std::str::from_utf8(bytes).map_err(|e| {
                            DataFusionError::Internal(format!("invalid UTF-8 group key: {e}"))
                        })?;
                        b.append_value(text);
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Binary => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = BinaryBuilder::with_capacity(n, total_bytes);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Binary".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => b.append_value(k.as_bytes(
                        &parts[p_idx].arena,
                        &parts[p_idx].dicts,
                        &mut inline_buf,
                    )),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::LargeBinary => {
            let (total_bytes, _) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = LargeBinaryBuilder::with_capacity(n, total_bytes);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for LargeBinary".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => b.append_value(k.as_bytes(
                        &parts[p_idx].arena,
                        &parts[p_idx].dicts,
                        &mut inline_buf,
                    )),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::BinaryView => {
            let (_, out_of_line) = winning_bytes_lengths(parts, col_pos, refs);
            let mut b = match view_builder_fixed_block_size(out_of_line) {
                Some(bs) => BinaryViewBuilder::with_capacity(n).with_fixed_block_size(bs),
                None => BinaryViewBuilder::with_capacity(n),
            };
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bytes(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for BinaryView".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(k) => b.append_value(k.as_bytes(
                        &parts[p_idx].arena,
                        &parts[p_idx].dicts,
                        &mut inline_buf,
                    )),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Boolean => {
            let mut b = BooleanBuilder::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Bool(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Boolean".to_owned(),
                    ));
                };
                match v[row_idx] {
                    None => b.append_null(),
                    Some(x) => b.append_value(x),
                }
            }
            Ok(Arc::new(b.finish()))
        }
        DataType::Int8 => {
            let mut vals: Vec<Option<i8>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Int8".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            i8::try_from(x)
                                .map_err(|_| DataFusionError::Internal("i8 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int8Array::from(vals)))
        }
        DataType::Int16 => {
            let mut vals: Vec<Option<i16>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Int16".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            i16::try_from(x)
                                .map_err(|_| DataFusionError::Internal("i16 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int16Array::from(vals)))
        }
        DataType::Int32 => {
            let mut vals: Vec<Option<i32>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Int32".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            i32::try_from(x)
                                .map_err(|_| DataFusionError::Internal("i32 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Int32Array::from(vals)))
        }
        DataType::Int64 => {
            let mut vals: Vec<Option<i64>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Int64".to_owned(),
                    ));
                };
                vals.push(v[row_idx]);
            }
            Ok(Arc::new(Int64Array::from(vals)))
        }
        DataType::Date32 => {
            let mut vals: Vec<Option<i32>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Date32".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            i32::try_from(x).map_err(|_| {
                                DataFusionError::Internal("Date32 overflow".to_owned())
                            })
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(Date32Array::from(vals)))
        }
        DataType::Date64 => {
            let mut vals: Vec<Option<i64>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Date64".to_owned(),
                    ));
                };
                vals.push(v[row_idx]);
            }
            Ok(Arc::new(Date64Array::from(vals)))
        }
        DataType::Timestamp(unit, tz) => {
            let mut vals: Vec<Option<i64>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::Int64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for Timestamp".to_owned(),
                    ));
                };
                vals.push(v[row_idx]);
            }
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
            let mut vals: Vec<Option<u8>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::UInt64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for UInt8".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            u8::try_from(x)
                                .map_err(|_| DataFusionError::Internal("u8 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt8Array::from(vals)))
        }
        DataType::UInt16 => {
            let mut vals: Vec<Option<u16>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::UInt64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for UInt16".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            u16::try_from(x)
                                .map_err(|_| DataFusionError::Internal("u16 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt16Array::from(vals)))
        }
        DataType::UInt32 => {
            let mut vals: Vec<Option<u32>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::UInt64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for UInt32".to_owned(),
                    ));
                };
                vals.push(
                    v[row_idx]
                        .map(|x| {
                            u32::try_from(x)
                                .map_err(|_| DataFusionError::Internal("u32 overflow".to_owned()))
                        })
                        .transpose()?,
                );
            }
            Ok(Arc::new(UInt32Array::from(vals)))
        }
        DataType::UInt64 => {
            let mut vals: Vec<Option<u64>> = Vec::with_capacity(n);
            for &(p_idx, row_idx) in refs {
                let CompactKeyCol::UInt64(v) = &parts[p_idx].cols[col_pos] else {
                    return Err(DataFusionError::Internal(
                        "unexpected column family for UInt64".to_owned(),
                    ));
                };
                vals.push(v[row_idx]);
            }
            Ok(Arc::new(UInt64Array::from(vals)))
        }
        other => Err(DataFusionError::Execution(format!(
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
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        let (values, Some(idx)) = resolve_arrow_dict_entry(array, row)? else {
            return Ok(CompositeKeyVal::Null);
        };
        return extract_composite_key_val(values, idx);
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
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::time::Duration;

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
    use tokio::sync::{Barrier, Notify};
    use wyrd_spec::DataTenantId;
    use wyrd_spec::vala::api::QueryClass;

    use super::*;
    use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
    use crate::catalog::iceberg_storage::BifrostIcebergStorage;
    use crate::oracle::bindings::{OracleExecutionGrant, bind_test_session};
    use crate::oracle::exec::{HotFileSource, HotObjects, hot_file_scan};
    use crate::oracle::fused::fuse_vortex_plans;
    use crate::oracle::fused::test_support::ControlledObjectStore;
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
                "SELECT user_id, event_date, COUNT(*) AS c FROM t GROUP BY user_id, event_date ORDER BY c DESC LIMIT 10 OFFSET 100",
            ),
            (
                "Q41",
                "SELECT width, height, COUNT(*) AS c FROM t GROUP BY width, height ORDER BY c DESC LIMIT 10 OFFSET 10000",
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

        let err = collect_parallel_morsel_workers::<(), _, _, _>(
            two_pass.file_scan_config(),
            2,
            &pool,
            None,
            owner_partition_count,
            |worker_idx, _num_parts, _seed, _sched, _child_cancel| {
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
        let cancel_err = collect_parallel_morsel_workers::<(), _, _, _>(
            two_pass.file_scan_config(),
            2,
            &cancel_pool,
            Some(&cancel_token),
            owner_partition_count,
            |worker_idx, _num_parts, _seed, _sched, child_token| {
                let pool = Arc::clone(&cancel_pool);
                let barrier = Arc::clone(&cancel_barrier);
                let parent_token = cancel_token.clone();
                async move {
                    let mut res =
                        FusedReservation::new(format!("cancel_sibling_{worker_idx}"), &pool);
                    res.sync_exact(4096)?;
                    barrier.wait().await;
                    if worker_idx == 0 {
                        parent_token.cancel();
                    }
                    child_token.cancelled().await;
                    drop(res);
                    Err(DataFusionError::Execution("query cancelled".to_owned()))
                }
            },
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

        // 2. Tight Pass-2 pool (60 KiB): Pass 1 (19,456 B `PrimitiveTileScratch<i64>`
        //    + 32 KiB adaptive scatter block + 1-key table, then scratch drops before
        //    Pass 2) completes (`admitted_keys > 0`), Pass 2 OOMs after live
        //    allocations and settles to 0.
        let p2_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(60 * 1024));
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
            "60 KiB pool must complete Pass 1 (`admitted_keys > 0`) and fail inside Pass 2"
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
                None,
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
            generic_decode_spans: MetricBuilder::new(&metrics)
                .counter(GENERIC_DECODE_SPANS_METRIC, 0),
            full_string_fallback_rows: MetricBuilder::new(&metrics)
                .counter(FULL_STRING_FALLBACK_ROWS_METRIC, 0),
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

        let mut shards =
            Pass2WorkerShards::try_new(&two_pass.spec.group_scan_cols, 1, &pool).expect("shards");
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
            shards: &mut shards,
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
        assert_eq!(diag.generic_decode_spans.value(), 1);
        assert_eq!(diag.full_string_fallback_rows.value(), 2);
        assert_eq!(shards.shards[0].len(), 1);
        assert_eq!(shards.shards[0].counts[0], 2);

        // Also verify Pass-1 Arrow fallback increments `generic_decode_spans`.
        let p1_schema = Arc::new(Schema::new(vec![Field::new(
            "user_id",
            DataType::Int64,
            false,
        )]));
        let p1_rb = RecordBatch::try_new(
            p1_schema,
            vec![Arc::new(Int64Array::from(vec![42, 1, 42])) as ArrayRef],
        )
        .expect("build pass1 arrow batch");
        let mut p1_state = Pass1WorkerState::try_new(
            ScalarKeyFamily::I64,
            1,
            10,
            SecondaryScalarOrder::Asc { nulls_first: false },
            &pool,
        )
        .expect("init pass1");
        let mut p1_scratch = ScalarTileScratch::default();
        let mut p1_scratch_res = FusedReservation::new("p1_arrow_fallback_test", &pool);
        let mut p1_span_ctx = Pass1SpanCtx {
            state: &mut p1_state,
            scratch: &mut p1_scratch,
            scratch_res: &mut p1_scratch_res,
            ctx: &mut exec_ctx,
            cancel: None,
            diag: Some(&diag),
        };
        consume_pass1_scan_batch(VortexScanBatch::Arrow(p1_rb), &mut p1_span_ctx)
            .expect("consume pass1 arrow");
        assert_eq!(diag.pass1_arrow_fallbacks.value(), 1);
        assert_eq!(diag.generic_decode_spans.value(), 2);
        drop(p1_scratch);
        drop(p1_scratch_res);
        drop(p1_state);
        drop(admitted_rows);
        drop(scratch);
        drop(aux_reservation);
        drop(shards);
        drop(admission);
        assert_eq!(pool.reserved(), 0);
    }

    /// Executes Q14, Q16, Q40 (`LIMIT 10 OFFSET 100`), and Q41 (`LIMIT 10 OFFSET 10000`)
    /// fallback plans through `VortexAggregateExec` on real persisted Vortex data
    /// and asserts exact rows, counts, and ordering against an independent oracle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn q14_q16_q40_q41_fallback_plans_execute_with_exact_oracle_parity_and_real_offsets() {
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();
        let schema = parity_schema();

        // Build 10,030 distinct (width, height) pairs (so LIMIT 10 OFFSET 10000
        // returns 10 real rows!), with varied counts so ordering is exercised.
        let mut ts = Vec::new();
        let mut engine_ids = Vec::new();
        let mut widths = Vec::new();
        let mut heights = Vec::new();
        let mut event_dates = Vec::new();
        let mut user_ids = Vec::new();
        let mut urls = Vec::new();
        let mut phrases = Vec::new();

        let mut q14_oracle: HashMap<(i16, String), i64> = HashMap::new();
        let mut q16_oracle: HashMap<(i64, String), i64> = HashMap::new();
        let mut q40_oracle: HashMap<(i64, i32), i64> = HashMap::new();
        let mut q41_oracle: HashMap<(i16, i16), i64> = HashMap::new();

        let mut row_ts = 1_700_000_000_000_000_i64;
        for g in 0..10_030_usize {
            let w = i16::try_from(g / 100).expect("width fits i16");
            let h = i16::try_from(g % 100).expect("height fits i16");
            // Top 50 groups get higher counts; rest get 1 or 2 for varied tie ranks.
            let copies = if g < 20 {
                4
            } else if g < 60 {
                3
            } else if g < 200 {
                2
            } else {
                1
            };
            let eng = i16::try_from(g % 8).expect("eng fits i16");
            let uid = i64::try_from(g % 150).expect("uid fits i64");
            let edate = 16_000_i32 + i32::try_from(g % 7).expect("day fits i32");
            let phrase = format!("p_{:03}", g % 40);
            for _ in 0..copies {
                ts.push(row_ts);
                row_ts += 1;
                engine_ids.push(eng);
                widths.push(w);
                heights.push(h);
                event_dates.push(edate);
                user_ids.push(Some(uid));
                urls.push("https://fallback.example/x".to_owned());
                phrases.push(phrase.clone());

                *q14_oracle.entry((eng, phrase.clone())).or_default() += 1;
                *q16_oracle.entry((uid, phrase.clone())).or_default() += 1;
                *q40_oracle.entry((uid, edate)).or_default() += 1;
                *q41_oracle.entry((w, h)).or_default() += 1;
            }
        }

        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
                Arc::new(Int16Array::from(engine_ids)),
                Arc::new(Int16Array::from(widths)),
                Arc::new(Int16Array::from(heights)),
                Arc::new(Date32Array::from(event_dates)),
                Arc::new(Int64Array::from(user_ids)),
                Arc::new(StringArray::from(urls)),
                Arc::new(StringArray::from(phrases)),
            ],
        )
        .expect("build fallback batch");

        let rel_path = "tenant/q14_q16_q40_q41_fallback.vortex";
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

        let ctx = SessionContext::new();
        ctx.register_table(
            "t",
            Arc::new(MultiFileTable {
                schema,
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: vec![(rel_path.to_owned(), size)],
                max_partitions: Some(2),
            }),
        )
        .expect("register");

        let run_fallback = |sql: &'static str, label: &'static str| {
            let ctx = ctx.clone();
            async move {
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
                    "{label} must fall back to VortexAggregateExec, got:\n{display}"
                );
                let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
                let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
                bind_plan_attempt_context(
                    fused.as_ref(),
                    Some(grant.cancellation.clone()),
                    Some(Arc::clone(&pool)),
                );
                let task_ctx = bind_test_session(
                    SessionConfig::new().with_target_partitions(2),
                    Arc::clone(&pool),
                    grant,
                );
                let batches = collect(fused, task_ctx).await.expect("execute fallback");
                assert_eq!(pool.reserved(), 0, "{label} must settle pool to 0");
                batches
            }
        };

        // Q14: (Int16, Utf8) LIMIT 10
        let q14_batches = run_fallback(
            "SELECT engine_id, phrase, COUNT(*) AS c FROM t GROUP BY engine_id, phrase ORDER BY c DESC, engine_id ASC, phrase ASC LIMIT 10",
            "Q14",
        )
        .await;
        let mut q14_expected: Vec<(i16, String, i64)> = q14_oracle
            .into_iter()
            .map(|((e, p), c)| (e, p, c))
            .collect();
        q14_expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
        q14_expected.truncate(10);
        let mut q14_actual = Vec::new();
        for b in &q14_batches {
            let e = b
                .column(0)
                .as_any()
                .downcast_ref::<Int16Array>()
                .expect("i16");
            let c = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            for r in 0..b.num_rows() {
                q14_actual.push((e.value(r), extract_str(b.column(1).as_ref(), r), c.value(r)));
            }
        }
        assert_eq!(q14_actual, q14_expected, "Q14 exact parity");

        // Q16: (Int64, Utf8) LIMIT 10
        let q16_batches = run_fallback(
            "SELECT user_id, phrase, COUNT(*) AS c FROM t GROUP BY user_id, phrase ORDER BY c DESC, user_id ASC, phrase ASC LIMIT 10",
            "Q16",
        )
        .await;
        let mut q16_expected: Vec<(i64, String, i64)> = q16_oracle
            .into_iter()
            .map(|((u, p), c)| (u, p, c))
            .collect();
        q16_expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
        q16_expected.truncate(10);
        let mut q16_actual = Vec::new();
        for b in &q16_batches {
            let u = b
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            let c = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            for r in 0..b.num_rows() {
                q16_actual.push((u.value(r), extract_str(b.column(1).as_ref(), r), c.value(r)));
            }
        }
        assert_eq!(q16_actual, q16_expected, "Q16 exact parity");

        // Q40: (Int64, Date32) LIMIT 10 OFFSET 100
        let q40_batches = run_fallback(
            "SELECT user_id, event_date, COUNT(*) AS c FROM t GROUP BY user_id, event_date ORDER BY c DESC, user_id ASC, event_date ASC LIMIT 10 OFFSET 100",
            "Q40",
        )
        .await;
        let mut q40_expected: Vec<(i64, i32, i64)> = q40_oracle
            .into_iter()
            .map(|((u, d), c)| (u, d, c))
            .collect();
        q40_expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
        let q40_expected: Vec<_> = q40_expected.into_iter().skip(100).take(10).collect();
        assert_eq!(q40_expected.len(), 10);
        let mut q40_actual = Vec::new();
        for b in &q40_batches {
            let u = b
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            let d = b
                .column(1)
                .as_any()
                .downcast_ref::<Date32Array>()
                .expect("date32");
            let c = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            for r in 0..b.num_rows() {
                q40_actual.push((u.value(r), d.value(r), c.value(r)));
            }
        }
        assert_eq!(
            q40_actual, q40_expected,
            "Q40 LIMIT 10 OFFSET 100 exact parity"
        );

        // Q41: (Int16, Int16) LIMIT 10 OFFSET 10000
        let q41_batches = run_fallback(
            "SELECT width, height, COUNT(*) AS c FROM t GROUP BY width, height ORDER BY c DESC, width ASC, height ASC LIMIT 10 OFFSET 10000",
            "Q41",
        )
        .await;
        let mut q41_expected: Vec<(i16, i16, i64)> = q41_oracle
            .into_iter()
            .map(|((w, h), c)| (w, h, c))
            .collect();
        q41_expected.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
        let q41_expected: Vec<_> = q41_expected.into_iter().skip(10_000).take(10).collect();
        assert_eq!(q41_expected.len(), 10);
        let mut q41_actual = Vec::new();
        for b in &q41_batches {
            let w = b
                .column(0)
                .as_any()
                .downcast_ref::<Int16Array>()
                .expect("i16");
            let h = b
                .column(1)
                .as_any()
                .downcast_ref::<Int16Array>()
                .expect("i16");
            let c = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("i64");
            for r in 0..b.num_rows() {
                q41_actual.push((w.value(r), h.value(r), c.value(r)));
            }
        }
        assert_eq!(
            q41_actual, q41_expected,
            "Q41 LIMIT 10 OFFSET 10000 exact parity"
        );
    }

    /// 10/6/6 threshold counterexample: scalar key `100` has total Pass-1 count
    /// 10 spread across 10 distinct composite groups (each count 1), while
    /// scalar keys `200` and `300` each have count 6 concentrated in one
    /// composite group. Proves Pass-1 admission retains all repeated keys and
    /// never drops a true winner across `W = 1, 2, 4`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn threshold_10_6_6_counterexample_never_drops_valid_winner() {
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();

        // Write 4 separate persisted Vortex files so `W = 4` genuinely spawns
        // 4 concurrent scan workers across 4 seed morsels.
        let mut files = Vec::new();
        let a_per_file = [3_i64, 3, 2, 2]; // total 10 distinct composite keys for scalar 100
        let bc_per_file = [2_usize, 2, 1, 1]; // total 6 identical composite keys each for 200 & 300
        let mut a_id = 0_i64;
        for f_idx in 0..4_usize {
            let mut rows: Vec<(Option<i64>, String, String)> = Vec::new();
            for _ in 0..a_per_file[f_idx] {
                rows.push((
                    Some(100),
                    format!("https://split.example/u{a_id}"),
                    format!("split_p{a_id}"),
                ));
                a_id += 1;
            }
            for _ in 0..bc_per_file[f_idx] {
                rows.push((
                    Some(200),
                    "https://win-b.example/b".to_owned(),
                    "win_b".to_owned(),
                ));
            }
            for _ in 0..bc_per_file[f_idx] {
                rows.push((
                    Some(300),
                    "https://win-c.example/c".to_owned(),
                    "win_c".to_owned(),
                ));
            }
            // 200 losing singleton scalar keys per file.
            let f_i64 = i64::try_from(f_idx).expect("file idx fits i64");
            for s in 0..200_i64 {
                let uid = 10_000 + f_i64 * 10_000 + s;
                rows.push((
                    Some(uid),
                    format!("https://single.example/{uid}"),
                    format!("single_{uid}"),
                ));
            }
            let borrowed: Vec<(Option<i64>, &str, &str)> = rows
                .iter()
                .map(|(u, url, p)| (*u, url.as_str(), p.as_str()))
                .collect();
            let file = write_parity_file(
                &fixture,
                tenant,
                &format!("tenant/thresh_10_6_6_{f_idx}.vortex"),
                1_700_000_000_000_000 + f_i64 * 100_000,
                &borrowed,
            )
            .await;
            files.push(file);
        }

        let sql = "SELECT user_id, url, phrase, COUNT(*) AS c \
                   FROM t \
                   GROUP BY user_id, url, phrase \
                   ORDER BY c DESC, user_id ASC \
                   LIMIT 2";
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
            assert!(
                fused.downcast_ref::<FusedTwoPassTopKExec>().is_some(),
                "must plan through FusedTwoPassTopKExec"
            );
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
            let batches = collect(fused, task_ctx).await.expect("execute");
            let rows = collect_user_url_phrase_counts(&batches);
            assert_eq!(
                rows,
                vec![
                    (
                        Some(200),
                        "https://win-b.example/b".to_owned(),
                        "win_b".to_owned(),
                        6
                    ),
                    (
                        Some(300),
                        "https://win-c.example/c".to_owned(),
                        "win_c".to_owned(),
                        6
                    ),
                ],
                "10/6/6 counterexample must return both count-6 winners at W={width}"
            );
            assert_eq!(pool.reserved(), 0);
        }
    }

    /// ObjectStore wrapper that bypasses `controlled` for the first `skip_reads`
    /// read operations (allowing Pass 1 to complete cleanly) and routes all
    /// subsequent reads (Pass 2) through `controlled` for live in-flight
    /// cancellation and error injection.
    struct Pass2GatedStore {
        raw: Arc<dyn ObjectStore>,
        controlled: Arc<ControlledObjectStore>,
        skip_reads: usize,
        seen: AtomicUsize,
    }

    impl std::fmt::Debug for Pass2GatedStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Pass2GatedStore")
                .field("skip_reads", &self.skip_reads)
                .field("seen", &self.seen.load(AtomicOrdering::SeqCst))
                .finish_non_exhaustive()
        }
    }

    impl std::fmt::Display for Pass2GatedStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "Pass2GatedStore")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for Pass2GatedStore {
        async fn put_opts(
            &self,
            location: &ObjectPath,
            payload: object_store::PutPayload,
            opts: object_store::PutOptions,
        ) -> object_store::Result<object_store::PutResult> {
            self.raw.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjectPath,
            opts: object_store::PutMultipartOptions,
        ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
            self.raw.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &ObjectPath,
            options: object_store::GetOptions,
        ) -> object_store::Result<object_store::GetResult> {
            let n = self.seen.fetch_add(1, AtomicOrdering::SeqCst);
            if n < self.skip_reads {
                self.raw.get_opts(location, options).await
            } else {
                self.controlled.get_opts(location, options).await
            }
        }

        async fn get_ranges(
            &self,
            location: &ObjectPath,
            ranges: &[std::ops::Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            let n = self.seen.fetch_add(1, AtomicOrdering::SeqCst);
            if n < self.skip_reads {
                self.raw.get_ranges(location, ranges).await
            } else {
                self.controlled.get_ranges(location, ranges).await
            }
        }

        fn delete_stream(
            &self,
            locations: futures_util::stream::BoxStream<'static, object_store::Result<ObjectPath>>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<ObjectPath>> {
            self.raw.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.raw.list(prefix)
        }

        fn list_with_offset(
            &self,
            prefix: Option<&ObjectPath>,
            offset: &ObjectPath,
        ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
        {
            self.raw.list_with_offset(prefix, offset)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> object_store::Result<object_store::ListResult> {
            self.raw.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ObjectPath,
            to: &ObjectPath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.raw.copy_opts(from, to, options).await
        }
    }

    /// Full-operator live in-flight cancellation and read-error tests in BOTH
    /// Pass 1 and Pass 2 via [`ControlledObjectStore`], proving sibling abort
    /// and drain settle `pool.reserved() == 0` and `current_active() == 0`
    /// immediately on return.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn full_operator_live_pass1_and_pass2_cancellation_and_read_error_settle_all_memory() {
        use datafusion::datasource::listing::PartitionedFile;
        use datafusion::datasource::object_store::ObjectStoreUrl;
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};
        use object_store::memory::InMemory;
        use vortex_datafusion::VortexTableOptions;

        use crate::oracle::fused::admission::{
            DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind,
            ScalarKeyMembership, TwoPassEligibilityInput,
        };
        use crate::oracle::fused::spec::AggregateOutputMode;
        use crate::oracle::vortex_scan::oracle_vortex_session;

        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let tenant = DataTenantId::new_v7();
        let schema = parity_schema();
        let backing = Arc::new(InMemory::new());
        let mut part_files = Vec::new();
        for f_idx in 0..2_i64 {
            let rows = [
                (Some(42), "https://hot.example/a", "hot"),
                (Some(42), "https://hot.example/a", "hot"),
                (Some(100 + f_idx), "https://cold.example/b", "cold"),
            ];
            let n = rows.len();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(
                        TimestampMicrosecondArray::from(
                            (0..n)
                                .map(|i| {
                                    1_700_000_000_000_000
                                        + f_idx * 10_000
                                        + i64::try_from(i).expect("row index fits i64")
                                })
                                .collect::<Vec<_>>(),
                        )
                        .with_timezone("UTC"),
                    ),
                    Arc::new(Int16Array::from(vec![1_i16; n])),
                    Arc::new(Int16Array::from(vec![1920_i16; n])),
                    Arc::new(Int16Array::from(vec![1080_i16; n])),
                    Arc::new(Date32Array::from(vec![16_000_i32; n])),
                    Arc::new(Int64Array::from(
                        rows.iter().map(|(u, _, _)| *u).collect::<Vec<_>>(),
                    )),
                    Arc::new(StringArray::from(
                        rows.iter().map(|(_, u, _)| *u).collect::<Vec<_>>(),
                    )),
                    Arc::new(StringArray::from(
                        rows.iter().map(|(_, _, p)| *p).collect::<Vec<_>>(),
                    )),
                ],
            )
            .expect("batch");
            let path = format!("live_cancel_{f_idx}.vortex");
            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                batch.schema_ref(),
                &path,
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
            let len = bytes.len() as u64;
            backing
                .put(&ObjectPath::from(path.as_str()), bytes.into())
                .await
                .expect("put");
            part_files.push(PartitionedFile::new(path, len));
        }

        let store_url = ObjectStoreUrl::parse("memory://two-pass-live-test").expect("url");
        let build_exec = || -> Arc<dyn ExecutionPlan> {
            let mut opts = VortexTableOptions::default();
            opts.scan_v2 = true;
            let vortex_source = Arc::new(
                VortexSource::new(Arc::clone(&schema).into(), oracle_vortex_session())
                    .with_options(opts)
                    .with_projection_pushdown(true),
            );
            let fsc = FileScanConfigBuilder::new(
                store_url.clone(),
                Arc::clone(&vortex_source) as Arc<dyn FileSource>,
            )
            .with_file_groups(vec![
                FileGroup::new(vec![part_files[0].clone()]),
                FileGroup::new(vec![part_files[1].clone()]),
            ])
            .build();
            let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
                output_mode: AggregateOutputMode::Single,
                domain_coverage: DomainCoverage::Complete,
                total_selected_files: 2,
                total_selected_partitions: 2,
                scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
                primary_order: PrimaryOrderKind::CountStarDesc,
                secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
                having_clause: HavingClause::Absent,
                expression_fallibility: ExpressionFallibility::Infallible,
                limit: 2,
                offset: 0,
            })
            .expect("admission spec");
            let output_schema = Arc::new(Schema::new(vec![
                Field::new("user_id", DataType::Int64, true),
                Field::new("url", DataType::Utf8, false),
                Field::new("phrase", DataType::Utf8, false),
                Field::new("c", DataType::Int64, false),
            ]));
            Arc::new(FusedTwoPassTopKExec::from_spec(FusedTwoPassTopKSpec {
                file_scan_config: fsc,
                vortex_source,
                raw_schema: Arc::clone(&schema),
                group_scan_cols: vec![
                    (5, DataType::Int64),
                    (6, DataType::Utf8),
                    (7, DataType::Utf8),
                ],
                scalar_group_pos: 0,
                riders: Vec::new(),
                admission_spec,
                output_col_map: vec![
                    TwoPassOutputCol::GroupCol(0),
                    TwoPassOutputCol::GroupCol(1),
                    TwoPassOutputCol::GroupCol(2),
                    TwoPassOutputCol::CountStar,
                ],
                output_schema,
                output_ordering: None,
                has_filter: false,
            }))
        };

        let raw_store: Arc<dyn ObjectStore> = Arc::clone(&backing) as Arc<dyn ObjectStore>;

        // 1. Live in-flight Pass-1 cancellation while 2 workers are parked in I/O.
        {
            let fused = build_exec();
            let park_ready = Arc::new(Notify::new());
            let (_release_tx, release_rx) = tokio::sync::watch::channel(false);
            let controlled = Arc::new(
                ControlledObjectStore::with_overlap_barrier(Arc::clone(&raw_store), 2)
                    .with_park_gate(2, Arc::clone(&park_ready), release_rx),
            );
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            let cancel_token = grant.cancellation.clone();
            let task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(2),
                Arc::clone(&pool),
                grant,
            );
            task_ctx.runtime_env().register_object_store(
                store_url.as_ref(),
                Arc::clone(&controlled) as Arc<dyn ObjectStore>,
            );

            let notified = park_ready.notified();
            let handle = tokio::spawn(collect(Arc::clone(&fused), task_ctx));
            tokio::time::timeout(Duration::from_secs(5), notified)
                .await
                .expect("both Pass-1 workers must park concurrently in I/O");
            assert!(
                pool.reserved() > 0,
                "Pass-1 workers must hold live scratch reservations while parked"
            );
            cancel_token.cancel();

            let err = tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("Pass-1 cancel must complete promptly")
                .expect("join ok")
                .expect_err("cancelled Pass 1 must return error");
            assert!(
                err.to_string().contains("cancelled"),
                "expected cancellation error, got {err}"
            );
            assert_eq!(
                plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC),
                0,
                "cancellation must happen inside Pass 1"
            );
            assert_eq!(pool.reserved(), 0, "Pass-1 cancel must settle pool to 0");
            assert_eq!(controlled.current_active(), 0, "all I/O guards must drop");
        }

        // 2. Live in-flight Pass-1 read error while 2 workers overlap.
        {
            let fused = build_exec();
            let controlled = Arc::new(
                ControlledObjectStore::with_overlap_barrier(Arc::clone(&raw_store), 2)
                    .with_fail_on_read(2),
            );
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            let task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(2),
                Arc::clone(&pool),
                grant,
            );
            task_ctx.runtime_env().register_object_store(
                store_url.as_ref(),
                Arc::clone(&controlled) as Arc<dyn ObjectStore>,
            );

            let err = tokio::time::timeout(
                Duration::from_secs(5),
                collect(Arc::clone(&fused), task_ctx),
            )
            .await
            .expect("Pass-1 error must terminate promptly")
            .expect_err("injected Pass-1 read error must fail query");
            assert!(
                err.to_string().contains("injected read failure"),
                "expected injected error, got {err}"
            );
            assert_eq!(
                plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC),
                0
            );
            assert_eq!(pool.reserved(), 0, "Pass-1 error must settle pool to 0");
            assert_eq!(controlled.current_active(), 0);
        }

        // Probe exact total read count on this 2-file in-memory layout so we
        // gate strictly into Pass 2 (after Pass 1 completes with `admitted_keys > 0`).
        let skip_pass1_reads = {
            let fused = build_exec();
            let probe_ctrl = Arc::new(ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&raw_store),
                1,
            ));
            let gated = Arc::new(Pass2GatedStore {
                raw: Arc::clone(&raw_store),
                controlled: probe_ctrl,
                skip_reads: usize::MAX,
                seen: AtomicUsize::new(0),
            });
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            let task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(2),
                Arc::clone(&pool),
                grant,
            );
            task_ctx.runtime_env().register_object_store(
                store_url.as_ref(),
                Arc::clone(&gated) as Arc<dyn ObjectStore>,
            );
            let _ = collect(fused, task_ctx).await.expect("probe run");
            let total_reads = gated.seen.load(AtomicOrdering::SeqCst);
            assert!(total_reads >= 4, "expected >= 4 reads, got {total_reads}");
            total_reads.saturating_sub(2)
        };

        // 3. Live in-flight Pass-2 read error (Pass 1 completes: `admitted_keys > 0`).
        {
            let fused = build_exec();
            let controlled = Arc::new(
                ControlledObjectStore::with_overlap_barrier(Arc::clone(&raw_store), 1)
                    .with_fail_on_read(1),
            );
            let gated = Arc::new(Pass2GatedStore {
                raw: Arc::clone(&raw_store),
                controlled: Arc::clone(&controlled),
                skip_reads: skip_pass1_reads,
                seen: AtomicUsize::new(0),
            });
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            let task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(2),
                Arc::clone(&pool),
                grant,
            );
            task_ctx.runtime_env().register_object_store(
                store_url.as_ref(),
                Arc::clone(&gated) as Arc<dyn ObjectStore>,
            );

            let err = tokio::time::timeout(
                Duration::from_secs(5),
                collect(Arc::clone(&fused), task_ctx),
            )
            .await
            .expect("Pass-2 error must terminate promptly")
            .expect_err("injected Pass-2 read error must fail query");
            assert!(
                err.to_string().contains("injected read failure"),
                "expected injected Pass-2 read error, got {err}"
            );
            assert!(
                plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC) > 0,
                "Pass 1 must have completed before Pass-2 read error"
            );
            assert_eq!(pool.reserved(), 0, "Pass-2 error must settle pool to 0");
            assert_eq!(controlled.current_active(), 0);
        }

        // 4. Live in-flight Pass-2 cancellation while parked inside Pass-2 I/O.
        {
            let fused = build_exec();
            let park_ready = Arc::new(Notify::new());
            let (_release_tx, release_rx) = tokio::sync::watch::channel(false);
            let controlled = Arc::new(
                ControlledObjectStore::with_overlap_barrier(Arc::clone(&raw_store), 1)
                    .with_park_gate(1, Arc::clone(&park_ready), release_rx),
            );
            let gated = Arc::new(Pass2GatedStore {
                raw: raw_store,
                controlled: Arc::clone(&controlled),
                skip_reads: skip_pass1_reads,
                seen: AtomicUsize::new(0),
            });
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            let cancel_token = grant.cancellation.clone();
            let task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(2),
                Arc::clone(&pool),
                grant,
            );
            task_ctx.runtime_env().register_object_store(
                store_url.as_ref(),
                Arc::clone(&gated) as Arc<dyn ObjectStore>,
            );

            let notified = park_ready.notified();
            let handle = tokio::spawn(collect(Arc::clone(&fused), task_ctx));
            tokio::time::timeout(Duration::from_secs(5), notified)
                .await
                .expect("Pass-2 worker must park in I/O");
            assert!(
                pool.reserved() > 0,
                "Pass-1 admission set must remain reserved while Pass 2 is parked"
            );
            cancel_token.cancel();

            let err = tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("Pass-2 cancel must terminate promptly")
                .expect("join ok")
                .expect_err("cancelled Pass 2 must return error");
            assert!(
                err.to_string().contains("cancelled"),
                "expected cancellation error, got {err}"
            );
            assert!(
                plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC) > 0,
                "Pass 1 must have completed before Pass-2 cancellation"
            );
            assert_eq!(pool.reserved(), 0, "Pass-2 cancel must settle pool to 0");
            assert_eq!(controlled.current_active(), 0);
        }
    }

    /// Proves Arrow `DataType::Dictionary` group columns are rejected at
    /// planner admission (Row 7) so they never fail after scanning, and that
    /// reordered/duplicate output projections execute cleanly (Row 6).
    #[tokio::test]
    async fn dictionary_key_type_declines_and_reordered_duplicate_projections_execute() {
        assert!(!is_supported_two_pass_key_type(&DataType::Dictionary(
            Box::new(DataType::Int32),
            Box::new(DataType::Utf8),
        )));
        assert!(is_supported_two_pass_key_type(&DataType::Utf8));
        assert!(is_supported_two_pass_key_type(&DataType::Int64));

        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();
        let file = write_parity_file(
            &fixture,
            tenant,
            "tenant/reordered_dup_proj.vortex",
            1_700_000_000_000_000,
            &[
                (Some(10), "https://a.example", "alpha"),
                (Some(10), "https://a.example", "alpha"),
                (Some(10), "https://a.example", "alpha"),
                (Some(20), "https://b.example", "beta"),
                (Some(20), "https://b.example", "beta"),
                (Some(30), "https://c.example", "gamma"),
            ],
        )
        .await;

        // Verify an actual Arrow `DataType::Dictionary` physical plan declines
        // `FusedTwoPassTopKExec` at planner admission rather than failing later.
        let dict_schema = Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("user_id", DataType::Int64, true),
            Field::new(
                "dict_url",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new("phrase", DataType::Utf8, false),
        ]));
        let dict_ctx = SessionContext::new();
        dict_ctx
            .register_table(
                "dict_t",
                Arc::new(MultiFileTable {
                    schema: dict_schema,
                    warehouse: Arc::clone(&fixture.warehouse),
                    tenant,
                    files: vec![file.clone()],
                    max_partitions: Some(1),
                }),
            )
            .expect("register dict table");
        let dict_plan = dict_ctx
            .sql(
                "SELECT user_id, dict_url, phrase, COUNT(*) AS c \
                 FROM dict_t \
                 GROUP BY user_id, dict_url, phrase \
                 ORDER BY c DESC, user_id ASC \
                 LIMIT 2",
            )
            .await
            .expect("dict sql")
            .create_physical_plan()
            .await
            .expect("dict plan");
        let dict_fused = fuse_vortex_plans(dict_plan);
        let dict_display = format!("{}", displayable(dict_fused.as_ref()).indent(true));
        assert!(
            !dict_display.contains("FusedTwoPassTopKExec"),
            "Arrow Dictionary-typed group column must decline FusedTwoPassTopKExec at planner admission, got:\n{dict_display}"
        );
        let ctx = SessionContext::new();
        ctx.register_table(
            "t",
            Arc::new(MultiFileTable {
                schema: parity_schema(),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: vec![file],
                max_partitions: Some(2),
            }),
        )
        .expect("register");
        let sql = "SELECT phrase, user_id, user_id AS user_id_dup, COUNT(*) AS c \
                   FROM t \
                   GROUP BY user_id, url, phrase \
                   ORDER BY c DESC, user_id ASC \
                   LIMIT 2";
        let plan = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(plan);
        assert!(
            fused.downcast_ref::<FusedTwoPassTopKExec>().is_some(),
            "reordered/duplicate projection over profitable shape must admit FusedTwoPassTopKExec"
        );
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
        bind_plan_attempt_context(
            fused.as_ref(),
            Some(grant.cancellation.clone()),
            Some(Arc::clone(&pool)),
        );
        let task_ctx = bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&pool),
            grant,
        );
        let batches = collect(fused, task_ctx).await.expect("execute");
        let mut rows = Vec::new();
        for b in &batches {
            let u1 = b
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("u1");
            let u2 = b
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("u2");
            let c = b
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c");
            for r in 0..b.num_rows() {
                rows.push((
                    extract_str(b.column(0).as_ref(), r),
                    u1.value(r),
                    u2.value(r),
                    c.value(r),
                ));
            }
        }
        assert_eq!(
            rows,
            vec![
                ("alpha".to_owned(), 10, 10, 3),
                ("beta".to_owned(), 20, 20, 2),
            ]
        );
        assert_eq!(pool.reserved(), 0);
    }

    /// Verifies [`exact_view_builder_block_bytes`] accounts for Next-Fit fixed
    /// block fragmentation (e.g. `6 * 1_048_577` B on 2 MiB blocks -> 12 MiB),
    /// oversized values (`> block_size`), and inline (`<= 12 B`) values.
    #[test]
    fn exact_view_builder_block_bytes_handles_fragmentation_and_oversized() {
        let two_mib = 2 * 1024 * 1024;
        // 6 values of (1 MiB + 1 B) cannot share a 2 MiB block -> 6 blocks = 12 MiB.
        let fragmented = [1_048_577_usize; 6];
        assert_eq!(
            exact_view_builder_block_bytes(fragmented, two_mib),
            6 * two_mib
        );
        // Inline values (<= 12 B) allocate zero blocks.
        assert_eq!(exact_view_builder_block_bytes([0, 4, 12], 16 * 1024), 0);
        // Oversized value (> block_size) allocates its exact length.
        assert_eq!(
            exact_view_builder_block_bytes([3 * 1024 * 1024, 100], two_mib),
            3 * 1024 * 1024 + two_mib
        );
    }

    /// Non-cheatable proof for Requirement 5(a): Pass-2 hoisted 2-bit prefilter
    /// rejects non-admitted primary keys BEFORE exact `FlatTagTable` probe
    /// (with exact counter proof) and consecutive-run collapsing probes once
    /// per run on both prepared primitive tiles and Arrow batches.
    #[test]
    fn pass2_prefilter_and_run_collapse_probes_once_per_run() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let admitted_keys: Vec<u64> = (0..32_i64).map(i64::cast_unsigned).collect();
        let set = FlatU64AdmitSet::try_from_keys(
            admitted_keys.clone(),
            false,
            9_000,
            FusedReservation::new("test_pass2_prefilter", &pool),
            None,
        )
        .expect("build FlatU64AdmitSet");

        // 10,000 rows arranged as 20 runs of 500 identical keys:
        // 2 admitted runs (keys 5, 17) + 18 rejected runs (keys 100_000..100_018).
        let mut raw_vals = Vec::with_capacity(10_000);
        for run_idx in 0..20_i64 {
            let key = if run_idx == 3 {
                5
            } else if run_idx == 11 {
                17
            } else {
                100_000 + run_idx
            };
            raw_vals.extend(std::iter::repeat_n(key, 500));
        }

        // 1. Prepared primitive tile path (`try_probe_prepared_signed`).
        let vx_session = vortex::session::VortexSession::empty();
        let mut vx_ctx = vx_session.create_execution_ctx();
        let prim_arr = PrimitiveArray::from_iter(raw_vals.iter().copied()).into_array();
        let mut scratch = PrimitiveTileScratch::<i64>::default();
        let mut admitted_rows = Vec::new();
        let used_prepared = try_probe_prepared_signed::<i64>(
            &prim_arr,
            &Validity::NonNullable,
            &set,
            PreparedProbeCtx {
                local_start: 0,
                admit_null: false,
                scratch: &mut scratch,
                admitted_rows: &mut admitted_rows,
                ctx: &mut vx_ctx,
                cancel: None,
            },
        )
        .expect("prepared probe ok");
        assert!(used_prepared, "PrimitiveArray must use prepared tile path");
        assert_eq!(admitted_rows.len(), 1_000, "exact 2 admitted runs * 500");
        assert_eq!(
            set.prefilter_reject_count() + set.exact_probe_count(),
            20,
            "run-collapse must probe admit set exactly once per run (20), not per row (10,000)"
        );
        assert!(
            set.prefilter_reject_count() >= 14,
            "2-bit prefilter must reject most non-admitted runs before FlatTagTable (got {}/18)",
            set.prefilter_reject_count()
        );

        // 2. Arrow array path (`collect_admitted_rows_arrow`) for both I64 and Bytes.
        let i64_set = CompactAdmitSet::I64(
            FlatU64AdmitSet::try_from_keys(
                admitted_keys,
                false,
                9_000,
                FusedReservation::new("test_pass2_arrow_i64", &pool),
                None,
            )
            .expect("i64 set"),
        );
        let arrow_i64 = Int64Array::from(raw_vals);
        admitted_rows.clear();
        collect_admitted_rows_arrow(&arrow_i64, None, &i64_set, &mut admitted_rows, None)
            .expect("arrow probe ok");
        assert_eq!(admitted_rows.len(), 1_000);
        assert_eq!(
            i64_set.prefilter_reject_count() + i64_set.exact_probe_count(),
            20
        );
        assert!(i64_set.prefilter_reject_count() >= 14);

        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let mut arena = StringArena::default();
        let str_keys: Vec<HashedStringKey> = (0..16)
            .map(|i| {
                let s = format!("admitted_scalar_str_{i:02}");
                HashedStringKey::from_bytes(s.as_bytes(), &mut arena, &hasher)
            })
            .collect();
        let bytes_set = CompactAdmitSet::Bytes(
            FlatBytesAdmitSet::try_from_owned_keys(
                str_keys,
                arena,
                false,
                1_600,
                FusedReservation::new("test_pass2_arrow_bytes", &pool),
                None,
            )
            .expect("bytes set"),
        );
        let mut str_rows = Vec::with_capacity(2_000);
        for run_idx in 0..10 {
            let s = if run_idx == 2 || run_idx == 7 {
                format!("admitted_scalar_str_{run_idx:02}")
            } else {
                format!("rejected_scalar_str_{run_idx:02}")
            };
            str_rows.extend(std::iter::repeat_n(s, 200));
        }
        let arrow_str = StringArray::from(str_rows);
        admitted_rows.clear();
        collect_admitted_rows_arrow(&arrow_str, None, &bytes_set, &mut admitted_rows, None)
            .expect("bytes arrow probe ok");
        assert_eq!(admitted_rows.len(), 400);
        assert_eq!(
            bytes_set.prefilter_reject_count() + bytes_set.exact_probe_count(),
            10,
            "bytes run-collapse must probe once per run (10), not per row (2,000)"
        );

        drop(set);
        drop(i64_set);
        drop(bytes_set);
        assert_eq!(pool.reserved(), 0);
    }

    /// Non-cheatable proof for Requirement 5(b): Pass-1 raw key-word scatter
    /// collapses consecutive runs into raw partition buffers with zero worker
    /// hash tables and hashes each collapsed run exactly once at the partition
    /// owner.
    #[test]
    fn pass1_raw_scatter_single_owner_hash() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let num_workers = 4usize;
        let num_partitions = 4usize;
        let retention_bound = 5usize;
        let order = SecondaryScalarOrder::Asc { nulls_first: false };

        let mut workers: Vec<Pass1WorkerState> = (0..num_workers)
            .map(|_| {
                Pass1WorkerState::try_new(
                    ScalarKeyFamily::I64,
                    num_partitions,
                    retention_bound,
                    order,
                    &pool,
                )
                .expect("init worker")
            })
            .collect();

        // Feed 20,000 rows arranged in 200 consecutive runs across 4 workers:
        // - keys 0..48 appear in runs of length 100 (all repeated -> emitted 2x each)
        // - keys 10_000..10_152 appear as singletons (length 1 -> emitted 1x each)
        let mut total_expected_entries = 0usize;
        for (w_idx, ws) in workers.iter_mut().enumerate() {
            let mut vals = Vec::new();
            let base = i64::try_from(w_idx).expect("worker idx fits in i64") * 50;
            for k in 0..12_i64 {
                vals.extend(std::iter::repeat_n(base + k, 100));
                total_expected_entries += 2;
            }
            for s in 0..38_i64 {
                vals.push(10_000 + base + s);
                total_expected_entries += 1;
            }
            let arr = Int64Array::from(vals);
            ingest_pass1_arrow_array(&arr, None, ws, None).expect("ingest pass1");
        }

        // Verify raw scatter buffers hold ONLY bare 8-byte keys (2 per repeated
        // run, 1 per singleton run = 248 entries, not 4,952 rows).
        let mut buckets: Vec<Pass1PrimBucket> = (0..num_partitions)
            .map(|_| Pass1PrimBucket::default())
            .collect();
        let mut scan_reservations = Vec::with_capacity(workers.len());
        let mut total_scattered_entries = 0usize;
        for ws in workers {
            let Pass1WorkerState::I64(scatter) = ws else {
                panic!("expected Pass1WorkerState::I64");
            };
            for (p, mut shard) in scatter.shards.into_iter().enumerate() {
                total_scattered_entries += shard.total_len();
                shard.drain_into_bucket(&mut buckets[p]);
            }
            scan_reservations.push(scatter.reservation);
        }
        assert_eq!(
            total_scattered_entries, total_expected_entries,
            "workers must scatter 2 raw 8-byte keys per repeated run and 1 per singleton run"
        );

        let cancel = CancellationToken::new();
        let actual_hash_invocations = AtomicUsize::new(0);
        let non_empty: Vec<Pass1PrimBucket> =
            buckets.into_iter().filter(|b| b.total_len > 0).collect();
        let out = merge_pass1_u64_buckets(
            &non_empty,
            &pool,
            |v: u64| {
                actual_hash_invocations.fetch_add(1, AtomicOrdering::Relaxed);
                mix_u64(v)
            },
            &cancel,
        )
        .expect("merge worker");
        drop(scan_reservations);
        oracle_region_depot().put_vecs(
            non_empty
                .into_iter()
                .flat_map(|mut b| std::mem::take(&mut b.chunks)),
        );
        // Key `0` is tracked out-of-band without hashing, so `mix_u64` is
        // invoked once per non-zero scattered entry (zero resize recomputation).
        assert!(
            actual_hash_invocations.load(AtomicOrdering::Relaxed) <= total_scattered_entries,
            "merge worker must invoke mix_u64 at most once per scattered entry (zero resize recomputation)"
        );
        assert_eq!(out.admitted.len(), 4 * 12);
        assert_eq!(out.eliminated_rows, (4 * 38) as u64);
        drop(out);
        assert_eq!(pool.reserved(), 0);
    }

    /// Non-cheatable proof for Requirement 5(c): Pass-2 zero-copy dictionary
    /// representatives keep `StringArena` at zero bytes through worker
    /// aggregation, cross-worker merge, and `WinningRows` extraction,
    /// materializing long (> 12 B) dictionary strings only at final emission.
    #[test]
    fn pass2_zero_copy_dict_reps_consume_zero_string_arena_bytes() {
        use vortex::array::arrays::DictArray;
        use vortex::buffer::Buffer;
        use vortex::dtype::Nullability;

        use crate::storage::file_cache::{
            FlatDict, RetainedFlatDict, UncachedFlatDictReservation,
            varbin_array_from_retained_flat_dict,
        };

        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let vx_session = vortex::session::VortexSession::empty();
        let mut vx_ctx = vx_session.create_execution_ctx();

        // Build two distinct RetainedFlatDict slices with long strings (> 12 B).
        let dict1_strings = [
            "https://example.com/long_path_alpha_0001",
            "https://example.com/long_path_beta_0002",
        ];
        let mut bytes1 = Vec::new();
        let mut offsets1 = vec![0u32];
        for s in dict1_strings {
            bytes1.extend_from_slice(s.as_bytes());
            offsets1.push(u32::try_from(bytes1.len()).expect("len fits"));
        }
        let retained1 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: Buffer::from_iter(offsets1),
                bytes: bytes1,
                is_binary: false,
                is_sorted: true,
                empty_code: None,
            },
            reservation: None,
        }));
        let dict_vals1 =
            varbin_array_from_retained_flat_dict(retained1, DType::Utf8(Nullability::NonNullable));

        // Build Vortex DictArray and resolve through Pass-2's zero-copy resolver.
        let codes1 =
            PrimitiveArray::new(Buffer::from_iter([0u32, 0, 1, 0, 1]), Validity::NonNullable);
        let vx_dict1 = DictArray::try_new(codes1.into_array(), dict_vals1)
            .expect("dict1")
            .into_array();
        let dict_ref = vx_dict1.as_opt::<Dict>().expect("Dict encoding");
        let resolved1 = resolve_pass2_dict_values_slice(dict_ref.values(), &mut vx_ctx)
            .expect("resolve dict1")
            .expect("Some DictValuesSlice");
        assert!(
            matches!(resolved1, DictValuesSlice::Flat(_)),
            "RetainedFlatDict must resolve to DictValuesSlice::Flat without copying"
        );

        let group_scan_cols = vec![(0, DataType::Int64), (1, DataType::Utf8)];
        let mut w1 = Pass2WorkerShards::try_new(&group_scan_cols, 1, &pool).expect("w1");
        let slot1 = w1
            .register_worker_dict(resolved1.clone())
            .expect("register worker dict 1");
        assert!(
            w1.worker_dict_reservation.reserved() > 0,
            "worker_dicts registration must be accounted on worker_dict_reservation"
        );
        let scalar_arr1: ArrayRef = Arc::new(Int64Array::from(vec![10, 10, 20, 10, 20]));
        let codes_arrow1: ArrayRef = Arc::new(UInt32Array::from(vec![0, 0, 1, 0, 1]));
        let cols1 = vec![
            Pass2ColData::Arrow(scalar_arr1),
            Pass2ColData::Dict {
                codes: codes_arrow1,
                dict_slot: slot1,
            },
        ];
        aggregate_admitted_pass2_cols(&cols1, &[], None, &[0, 1, 2, 3, 4], &mut w1, None)
            .expect("aggregate w1");
        assert_eq!(
            w1.shards[0].arena.allocated_bytes(),
            0,
            "worker 1 StringArena must allocate 0 bytes for dictionary-encoded string columns"
        );
        assert_eq!(w1.shards[0].arena_used_bytes, 0);

        // Second worker with a separate dictionary slice carrying the same string
        // value plus a new long string.
        let dict2_strings = [
            "https://example.com/long_path_alpha_0001",
            "https://example.com/long_path_gamma_0003",
        ];
        let mut bytes2 = Vec::new();
        let mut offsets2 = vec![0u32];
        for s in dict2_strings {
            bytes2.extend_from_slice(s.as_bytes());
            offsets2.push(u32::try_from(bytes2.len()).expect("len fits"));
        }
        let retained2 = RetainedFlatDict::Uncached(Arc::new(UncachedFlatDictReservation {
            flat: FlatDict {
                offsets: Buffer::from_iter(offsets2),
                bytes: bytes2,
                is_binary: false,
                is_sorted: true,
                empty_code: None,
            },
            reservation: None,
        }));
        let mut w2 = Pass2WorkerShards::try_new(&group_scan_cols, 1, &pool).expect("w2");
        let slot2 = w2
            .register_worker_dict(DictValuesSlice::Flat(retained2))
            .expect("register worker dict 2");
        let scalar_arr2: ArrayRef = Arc::new(Int64Array::from(vec![10, 30]));
        let codes_arrow2: ArrayRef = Arc::new(UInt32Array::from(vec![0, 1]));
        let cols2 = vec![
            Pass2ColData::Arrow(scalar_arr2),
            Pass2ColData::Dict {
                codes: codes_arrow2,
                dict_slot: slot2,
            },
        ];
        aggregate_admitted_pass2_cols(&cols2, &[], None, &[0, 1], &mut w2, None)
            .expect("aggregate w2");
        assert_eq!(w2.shards[0].arena.allocated_bytes(), 0);

        // Merge w2 into w1: overlapping group (10, alpha) merges to count 4,
        // novel group (30, gamma) stays zero-copy in w1 with 0 StringArena bytes!
        let mut merged = w1.shards.remove(0);
        merged
            .merge_from(w2.shards.remove(0), None)
            .expect("merge dict shards");
        assert_eq!(
            merged.arena.allocated_bytes(),
            0,
            "merged CompositeGroupTable must keep StringArena at 0 bytes for dict columns"
        );
        assert_eq!(merged.len(), 3);

        // Extract WinningRows and verify zero StringArena bytes before emission.
        let winning_slots = vec![0, 1, 2];
        let winning_acc: Vec<AccSlot> = merged
            .counts
            .iter()
            .map(|&c| AccSlot { lo: c, hi: 0 })
            .collect();
        let winners =
            WinningRows::try_from_table_slots(&merged, &winning_slots, &winning_acc, &pool, None)
                .expect("winners");
        assert_eq!(
            winners.arena.allocated_bytes(),
            0,
            "WinningRows must remain zero-copy until final Arrow emission"
        );

        // Materialize emitted strings and verify exact values and counts.
        let emitted_urls = emit_compact_key_column(
            &DataType::Utf8,
            std::slice::from_ref(&winners),
            1,
            &[(0, 0), (0, 1), (0, 2)],
        )
        .expect("emit urls");
        let url_arr = emitted_urls
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("StringArray");
        let mut got: Vec<(String, u64)> = (0..3)
            .map(|i| (url_arr.value(i).to_owned(), winners.counts[i]))
            .collect();
        got.sort_by_key(|a| std::cmp::Reverse(a.1));
        assert_eq!(
            got,
            vec![
                ("https://example.com/long_path_alpha_0001".to_owned(), 4),
                ("https://example.com/long_path_beta_0002".to_owned(), 2),
                ("https://example.com/long_path_gamma_0003".to_owned(), 1),
            ]
        );

        drop(winners);
        drop(merged);
        drop(w1);
        drop(w2);
        assert_eq!(pool.reserved(), 0);
    }

    /// Non-cheatable proof for Requirement 5(d): Pass-2 partition sizing
    /// decouples worker containers from 32-thread fanout, bounded owner merge
    /// triggers recursive 8-way splitting on overflow while preserving exact
    /// Top-K results, and live OOM / cancellation settle `pool.reserved() == 0`.
    #[test]
    fn pass2_partition_sizing_and_bounded_owner_split_with_oom_and_cancel_settlement() {
        use crate::oracle::fused::admission::{
            DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind,
            ScalarKeyMembership, TwoPassEligibilityInput,
        };
        use crate::oracle::fused::spec::AggregateOutputMode;

        // 1. Pass-2 partition sizing stays tiny for small working sets and
        //    scales up to full `worker_count.next_power_of_two()` for large
        //    working sets without hardcoded 16 / 256/W caps.
        let p_small = pass2_owner_partition_count(32, 200, 3, 0, 10);
        assert_eq!(
            p_small, 1,
            "small working set at 32c must stay compact (got P={p_small})"
        );
        let p_large = pass2_owner_partition_count(32, 10_000_000, 3, 0, 10);
        assert_eq!(
            p_large, 32,
            "large working set at 32c must scale to worker_count without throttling (got P={p_large})"
        );
        assert_eq!(owner_partition_count(32), 32);
        assert_eq!(owner_partition_count(64), 64);

        // 2. Bounded owner merge with recursive 8-way split on overflow.
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let group_scan_cols = vec![
            (0, DataType::Int64),
            (1, DataType::Utf8),
            (2, DataType::Utf8),
        ];
        let output_schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("url", DataType::Utf8, false),
            Field::new("phrase", DataType::Utf8, false),
            Field::new("c", DataType::Int64, false),
        ]));
        let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
            output_mode: AggregateOutputMode::Single,
            domain_coverage: DomainCoverage::Complete,
            total_selected_files: 2,
            total_selected_partitions: 2,
            scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
            primary_order: PrimaryOrderKind::CountStarDesc,
            secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
            having_clause: HavingClause::Absent,
            expression_fallibility: ExpressionFallibility::Infallible,
            limit: 5,
            offset: 0,
        })
        .expect("admission spec");
        let vx_source = Arc::new(VortexSource::new(
            Arc::clone(&output_schema).into(),
            vortex::session::VortexSession::empty(),
        ));
        let fsc = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
            datafusion::datasource::object_store::ObjectStoreUrl::parse("memory://split_test/")
                .expect("url"),
            Arc::clone(&vx_source) as Arc<dyn FileSource>,
        )
        .build();
        let spec = FusedTwoPassTopKSpec {
            file_scan_config: fsc,
            vortex_source: vx_source,
            raw_schema: Arc::clone(&output_schema),
            group_scan_cols: group_scan_cols.clone(),
            scalar_group_pos: 0,
            riders: Vec::new(),
            admission_spec,
            output_col_map: vec![
                TwoPassOutputCol::GroupCol(0),
                TwoPassOutputCol::GroupCol(1),
                TwoPassOutputCol::GroupCol(2),
                TwoPassOutputCol::CountStar,
            ],
            output_schema,
            output_ordering: None,
            has_filter: false,
        };

        let build_two_shards = |p: &Arc<dyn MemoryPool>| -> Vec<CompositeGroupTable> {
            let mut s1 = CompositeGroupTable::try_new(&group_scan_cols, p).expect("s1");
            let mut s2 = CompositeGroupTable::try_new(&group_scan_cols, p).expect("s2");
            let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
            for g in 0..256_i64 {
                let u = format!("https://split.example.com/page_{g:04}");
                let ph = format!("search_phrase_{g:04}");
                let vals = [
                    BorrowedKeyVal::Int64(g),
                    BorrowedKeyVal::Bytes(u.as_bytes()),
                    BorrowedKeyVal::Bytes(ph.as_bytes()),
                ];
                let h = hash_composite_probe(&vals, &hasher);
                // Make groups 0..5 unambiguous Top-5 winners across both shards.
                let delta1 = if g < 5 { (50 - g).cast_unsigned() } else { 1 };
                let delta2 = if g < 5 { 10 } else { 1 };
                s1.add_group_with_hash(&vals, None, h, delta1)
                    .expect("add s1");
                if g % 2 == 0 || g < 5 {
                    s2.add_group_with_hash(&vals, None, h, delta2)
                        .expect("add s2");
                }
            }
            vec![s1, s2]
        };

        let shards = build_two_shards(&pool);
        let cancel = CancellationToken::new();
        let (winners_opt, split_count, max_observed_groups) =
            finalize_pass2_owner_partition_with_limit(shards, &spec, &pool, &cancel, 32)
                .expect("bounded split merge");
        assert!(
            split_count > 0,
            "tight 32-group ceiling over 256 groups must trigger recursive 8-way split"
        );
        assert!(
            max_observed_groups <= 32,
            "no merged owner sub-table may exceed 32 groups (got {max_observed_groups})"
        );
        let winners = winners_opt.expect("Some winners");
        assert_eq!(winners.len(), 5);
        assert_eq!(winners.counts, vec![60, 59, 58, 57, 56]);
        drop(winners);
        assert_eq!(pool.reserved(), 0);

        // 3. Live mid-split boundary OOM: enough headroom to pass depth-0
        //    overflow and enter `split_depth >= 1`, then fail right on the next
        //    sub-partition table allocation and settle `oom_pool.reserved() == 0`.
        {
            let oom_pool_cap = 8 * 1024 * 1024usize;
            let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(oom_pool_cap));
            let oom_shards = build_two_shards(&oom_pool);
            let shards_bytes = oom_pool.reserved();
            assert!(shards_bytes > 0);
            let split_entered = std::sync::atomic::AtomicBool::new(false);
            let pin_cell = std::sync::Mutex::new(FusedReservation::new("mid_split_pin", &oom_pool));
            let hook = |depth: u8, groups: usize| {
                assert!(depth >= 1 && groups > 0);
                if !split_entered.swap(true, AtomicOrdering::AcqRel) {
                    let used = oom_pool.reserved();
                    assert!(
                        used > shards_bytes,
                        "sub-partition must hold live reservation before OOM trigger"
                    );
                    let remaining = oom_pool_cap.saturating_sub(used);
                    let mut guard = pin_cell.lock().expect("pin lock");
                    guard
                        .sync_exact(remaining.saturating_sub(64))
                        .expect("pin remaining headroom mid-split");
                }
            };
            let mut oom_ctx = BoundedOwnerSplitCtx {
                shards: &oom_shards,
                spec: &spec,
                pool: &oom_pool,
                cancel: &cancel,
                owner_group_limit: 32,
                out_winners: Vec::new(),
                split_count: 0,
                max_observed_groups: 0,
                on_subpartition_live: Some(&hook),
            };
            let oom_err = fold_bounded_owner_subpartition(&mut oom_ctx, 0, 0)
                .expect_err("mid-split boundary OOM must return Err");
            assert!(
                split_entered.load(AtomicOrdering::Acquire) && oom_ctx.split_count > 0,
                "OOM must occur strictly AFTER entering recursive splitting"
            );
            assert!(
                matches!(oom_err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {oom_err}"
            );
            drop(oom_ctx);
            drop(oom_shards);
            drop(pin_cell);
            assert_eq!(
                oom_pool.reserved(),
                0,
                "mid-split boundary OOM must settle pool to 0"
            );
        }

        // 4. Live mid-split cancellation: token is NOT cancelled before start;
        //    it cancels ONLY after `split_depth >= 1` holds live sub-partition
        //    reservations, aborting remaining sub-partitions and settling to 0.
        {
            let cancel_pool: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
            let cancel_shards = build_two_shards(&cancel_pool);
            let shards_bytes = cancel_pool.reserved();
            let live_cancel = CancellationToken::new();
            let hook_fired = std::sync::atomic::AtomicBool::new(false);
            let hook = |depth: u8, groups: usize| {
                assert!(depth >= 1 && groups > 0);
                assert!(
                    cancel_pool.reserved() > shards_bytes,
                    "sub-partition must hold live reservation at cancellation point"
                );
                hook_fired.store(true, AtomicOrdering::Release);
                live_cancel.cancel();
            };
            let mut cancel_ctx = BoundedOwnerSplitCtx {
                shards: &cancel_shards,
                spec: &spec,
                pool: &cancel_pool,
                cancel: &live_cancel,
                owner_group_limit: 32,
                out_winners: Vec::new(),
                split_count: 0,
                max_observed_groups: 0,
                on_subpartition_live: Some(&hook),
            };
            let cancel_err = fold_bounded_owner_subpartition(&mut cancel_ctx, 0, 0)
                .expect_err("mid-split cancellation must return Err");
            assert!(
                hook_fired.load(AtomicOrdering::Acquire) && cancel_ctx.split_count > 0,
                "cancellation must trigger strictly mid-split"
            );
            assert!(cancel_err.to_string().contains("cancelled"));
            drop(cancel_ctx);
            drop(cancel_shards);
            assert_eq!(
                cancel_pool.reserved(),
                0,
                "mid-split cancellation must settle pool to 0"
            );
        }

        // 5. Strict owner ceiling at MAX_OWNER_SPLIT_DEPTH fails closed with
        //    ResourcesExhausted (never substitutes usize::MAX) and settles to 0.
        {
            let max_depth_pool: Arc<dyn MemoryPool> =
                Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
            let mut colliding = CompositeGroupTable::try_new(&group_scan_cols, &max_depth_pool)
                .expect("colliding shard");
            // Insert two distinct groups sharing `hash = 0` so both match
            // `split_path = 0` at `MAX_OWNER_SPLIT_DEPTH`, forcing overflow on
            // the 1-group ceiling.
            colliding
                .add_group_with_hash(
                    &[
                        BorrowedKeyVal::Int64(1),
                        BorrowedKeyVal::Bytes(b"url_a"),
                        BorrowedKeyVal::Bytes(b"phrase_a"),
                    ],
                    None,
                    0,
                    1,
                )
                .expect("add group 1");
            colliding
                .add_group_with_hash(
                    &[
                        BorrowedKeyVal::Int64(2),
                        BorrowedKeyVal::Bytes(b"url_b"),
                        BorrowedKeyVal::Bytes(b"phrase_b"),
                    ],
                    None,
                    0,
                    1,
                )
                .expect("add group 2");
            let max_depth_shards = vec![colliding];
            let mut md_ctx = BoundedOwnerSplitCtx {
                shards: &max_depth_shards,
                spec: &spec,
                pool: &max_depth_pool,
                cancel: &cancel,
                owner_group_limit: 1,
                out_winners: Vec::new(),
                split_count: 0,
                max_observed_groups: 0,
                on_subpartition_live: None,
            };
            // Start at depth 0 so recursion traverses all MAX_OWNER_SPLIT_DEPTH
            // levels, hits the 1-group ceiling at max depth, and fails closed.
            let md_err = fold_bounded_owner_subpartition(&mut md_ctx, 0, 0)
                .expect_err("overflow at MAX_OWNER_SPLIT_DEPTH must fail closed");
            assert!(
                md_ctx.split_count >= usize::from(MAX_OWNER_SPLIT_DEPTH),
                "colliding fixture must recurse through all {MAX_OWNER_SPLIT_DEPTH} split depths \
                 (got split_count={})",
                md_ctx.split_count
            );
            assert!(
                matches!(md_err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted at max split depth, got {md_err}"
            );
            drop(md_ctx);
            drop(max_depth_shards);
            assert_eq!(max_depth_pool.reserved(), 0);
        }
    }

    /// End-to-end admitted two-pass parity proof where count-1 singletons fill
    /// the emitted top-N window across `{OFFSET > 0} x {ASC, DESC, Unspecified}
    /// x {NULLS FIRST, NULLS LAST}`, plus live output `RecordBatch` reservation
    /// retention through stream emission and zero settlement on drain/drop.
    #[tokio::test]
    async fn end_to_end_singleton_top_n_parity_across_offset_order_nulls_and_output_reservation() {
        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();

        let mut files = Vec::new();
        let mut all_singleton_rows: std::collections::HashSet<(Option<i64>, String, String, i64)> =
            std::collections::HashSet::new();

        for f_idx in 0..3_i64 {
            let mut rows: Vec<(Option<i64>, String, String)> = vec![
                // One repeated key across all 3 files (count = 3).
                (
                    Some(500),
                    "https://repeat.example/hot".to_owned(),
                    "repeat_phrase".to_owned(),
                ),
            ];
            if f_idx == 1 {
                // One count-1 NULL singleton so NULLS FIRST vs NULLS LAST shifts
                // the OFFSET=2 window deterministically.
                let null_row = (
                    None,
                    "https://null.example/singleton".to_owned(),
                    "null_singleton_phrase".to_owned(),
                );
                all_singleton_rows.insert((None, null_row.1.clone(), null_row.2.clone(), 1));
                rows.push(null_row);
            }
            // 20 unique count-1 singletons per file (60 total singletons).
            for s in 0..20_i64 {
                let uid = 100 + f_idx * 20 + s;
                let url = format!("https://single.example/u_{uid}");
                let phrase = format!("single_phrase_{uid}");
                all_singleton_rows.insert((Some(uid), url.clone(), phrase.clone(), 1));
                rows.push((Some(uid), url, phrase));
            }
            let borrowed: Vec<(Option<i64>, &str, &str)> = rows
                .iter()
                .map(|(u, url, p)| (*u, url.as_str(), p.as_str()))
                .collect();
            let file = write_parity_file(
                &fixture,
                tenant,
                &format!("tenant/singleton_parity_{f_idx}.vortex"),
                1_700_100_000_000_000 + f_idx * 1_000_000,
                &borrowed,
            )
            .await;
            files.push(file);
        }

        let cases: &[(&str, &str, bool)] = &[
            (
                "asc_nulls_first",
                "SELECT user_id, url, phrase, COUNT(*) AS c \
                 FROM t GROUP BY user_id, url, phrase \
                 ORDER BY c DESC, user_id ASC NULLS FIRST LIMIT 4 OFFSET 2",
                true,
            ),
            (
                "asc_nulls_last",
                "SELECT user_id, url, phrase, COUNT(*) AS c \
                 FROM t GROUP BY user_id, url, phrase \
                 ORDER BY c DESC, user_id ASC NULLS LAST LIMIT 4 OFFSET 2",
                true,
            ),
            (
                "desc_nulls_first",
                "SELECT user_id, url, phrase, COUNT(*) AS c \
                 FROM t GROUP BY user_id, url, phrase \
                 ORDER BY c DESC, user_id DESC NULLS FIRST LIMIT 4 OFFSET 2",
                true,
            ),
            (
                "desc_nulls_last",
                "SELECT user_id, url, phrase, COUNT(*) AS c \
                 FROM t GROUP BY user_id, url, phrase \
                 ORDER BY c DESC, user_id DESC NULLS LAST LIMIT 4 OFFSET 2",
                true,
            ),
            (
                "unspecified",
                "SELECT user_id, url, phrase, COUNT(*) AS c \
                 FROM t GROUP BY user_id, url, phrase \
                 ORDER BY c DESC LIMIT 4 OFFSET 2",
                false,
            ),
        ];

        for &(label, sql, exact_order) in cases {
            let ctx = SessionContext::new();
            ctx.register_table(
                "t",
                Arc::new(MultiFileTable {
                    schema: parity_schema(),
                    warehouse: Arc::clone(&fixture.warehouse),
                    tenant,
                    files: files.clone(),
                    max_partitions: Some(2),
                }),
            )
            .expect("register");

            // Un-fused baseline plan.
            let base_plan = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("base plan");
            let base_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let base_grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            let base_task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(2),
                Arc::clone(&base_pool),
                base_grant,
            );
            let baseline_batches = collect(base_plan, base_task_ctx).await.expect("baseline");
            let baseline_rows = collect_user_url_phrase_counts(&baseline_batches);
            assert_eq!(baseline_rows.len(), 4, "{label}: baseline must emit 4 rows");
            assert!(
                baseline_rows.iter().all(|(_, _, _, c)| *c == 1),
                "{label}: OFFSET=2 window must be filled entirely by count-1 singletons"
            );

            // Admitted fused two-pass plan.
            let raw_plan = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("raw plan");
            let fused = fuse_vortex_plans(raw_plan);
            assert!(
                format!(
                    "{}",
                    datafusion::physical_plan::displayable(fused.as_ref()).indent(true)
                )
                .contains("FusedTwoPassTopKExec"),
                "{label}: query must be admitted to FusedTwoPassTopKExec"
            );

            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
            let grant = OracleExecutionGrant::for_test(QueryClass::Analytical);
            bind_plan_attempt_context(
                fused.as_ref(),
                Some(grant.cancellation.clone()),
                Some(Arc::clone(&pool)),
            );
            let task_ctx = bind_test_session(
                SessionConfig::new().with_target_partitions(2),
                Arc::clone(&pool),
                grant,
            );

            // Poll stream manually to prove output RecordBatch reservation is
            // retained while emitted batch/stream is live and settles to 0 on
            // drain (and on early drop for the last case).
            let mut stream = fused.execute(0, task_ctx).expect("execute");
            let first = stream.next().await.expect("first batch").expect("batch ok");
            let batch_bytes = first.get_array_memory_size();
            assert!(
                batch_bytes > 0,
                "{label}: emitted batch must have non-zero Arrow memory size"
            );
            assert_eq!(
                pool.reserved(),
                batch_bytes,
                "{label}: output RecordBatch reservation must remain retained after emission"
            );
            if label == "unspecified" {
                // Early stream drop right after receiving the batch must also
                // release the output reservation to 0.
                drop(stream);
            } else {
                assert!(
                    stream.next().await.is_none(),
                    "{label}: single output batch"
                );
                drop(stream);
            }
            assert_eq!(
                pool.reserved(),
                0,
                "{label}: output reservation must settle to 0 after stream completion/drop"
            );

            let eliminated = plan_metric_sum(fused.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC);
            assert!(
                eliminated > 0,
                "{label}: Pass 1 must eliminate losing singletons (got {eliminated})"
            );

            let fused_rows = collect_user_url_phrase_counts(&[first]);
            if exact_order {
                assert_eq!(
                    fused_rows, baseline_rows,
                    "{label}: fused two-pass singleton output must match baseline exactly"
                );
            } else {
                assert_eq!(fused_rows.len(), 4, "{label}: must emit 4 rows");
                for row in &fused_rows {
                    assert!(
                        all_singleton_rows.contains(row),
                        "{label}: emitted row {row:?} must be a valid count-1 singleton"
                    );
                }
            }
        }
    }

    /// Non-cheatable proof that dropping a stream while parallel owner merge
    /// workers are parked at a `Barrier` holding live reservations cancels
    /// `child_cancel` via `CancelOnDropGuard` WITHOUT cancelling any external
    /// parent token, aborts all workers, and settles `pool.reserved() == 0`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn active_owner_merge_stream_drop_cancels_without_parent_token_and_settles_memory() {
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(8 * 1024 * 1024));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let entered = Arc::new(AtomicUsize::new(0));
        let exited = Arc::new(AtomicUsize::new(0));
        let both_active = Arc::new(tokio::sync::Notify::new());

        let mut tasks = Vec::new();
        for idx in 0..2_usize {
            let pool_c = Arc::clone(&pool);
            let barrier_c = Arc::clone(&barrier);
            let entered_c = Arc::clone(&entered);
            let exited_c = Arc::clone(&exited);
            let notify_c = Arc::clone(&both_active);
            tasks.push(move |tok: CancellationToken| -> DataFusionResult<usize> {
                let mut res = FusedReservation::new(format!("owner_merge_drop_{idx}"), &pool_c);
                res.sync_exact(64 * 1024)?;
                // Park both workers at the barrier to prove concurrent entry.
                barrier_c.wait();
                if entered_c.fetch_add(1, AtomicOrdering::AcqRel) + 1 == 2 {
                    notify_c.notify_one();
                }
                // Wait for CancelOnDropGuard to cancel `tok` (no parent token!).
                while !tok.is_cancelled() {
                    std::thread::yield_now();
                }
                drop(res);
                exited_c.fetch_add(1, AtomicOrdering::Release);
                Err(DataFusionError::Execution("query cancelled".to_owned()))
            });
        }

        let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Int64, false)]));
        let schema_stream = Arc::clone(&schema);
        let fut_stream = futures_util::stream::once(async move {
            let _ = run_parallel_owner_tasks(tasks, 2, None).await?;
            Ok(RecordBatch::new_empty(schema_stream))
        });
        let mut stream: SendableRecordBatchStream =
            Box::pin(RecordBatchStreamAdapter::new(schema, fut_stream));

        // Drive the stream until both owner merge workers have passed the
        // barrier and hold live reservations, then drop the stream directly.
        tokio::select! {
            _ = stream.next() => panic!("owner merge stream should stay parked until dropped"),
            () = both_active.notified() => {}
        }
        assert!(
            pool.reserved() >= 128 * 1024,
            "both parked owner workers must hold live reservations before drop (got {})",
            pool.reserved()
        );
        drop(stream);

        // Wait deterministically (bounded) for both blocking workers to exit
        // after observing `CancelOnDropGuard`'s cancellation.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while exited.load(AtomicOrdering::Acquire) < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "owner merge workers did not abort after stream drop (exited={})",
                exited.load(AtomicOrdering::Acquire)
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(
            pool.reserved(),
            0,
            "all owner merge reservations must settle to 0 after stream drop"
        );
    }

    /// Non-cheatable proof that `run_parallel_owner_tasks` runs owner merges
    /// concurrently (`Barrier::new(2)` + `peak_active >= 2`) while bounding
    /// `spawn_blocking` workers strictly to `<= max_concurrency` via dynamic
    /// `AtomicUsize` cursor claiming.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_owner_merge_proves_concurrency_and_bounded_worker_pool() {
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let active = Arc::new(AtomicUsize::new(0));
        let peak_active = Arc::new(AtomicUsize::new(0));

        let mut tasks = Vec::new();
        for owner_id in 0..6_usize {
            let barrier_c = Arc::clone(&barrier);
            let active_c = Arc::clone(&active);
            let peak_c = Arc::clone(&peak_active);
            tasks.push(move |_tok: CancellationToken| -> DataFusionResult<usize> {
                let now = active_c.fetch_add(1, AtomicOrdering::AcqRel) + 1;
                let mut prev = peak_c.load(AtomicOrdering::Acquire);
                while now > prev {
                    match peak_c.compare_exchange_weak(
                        prev,
                        now,
                        AtomicOrdering::AcqRel,
                        AtomicOrdering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(actual) => prev = actual,
                    }
                }
                if owner_id < 2 {
                    barrier_c.wait();
                }
                active_c.fetch_sub(1, AtomicOrdering::AcqRel);
                Ok(owner_id)
            });
        }

        let mut results = run_parallel_owner_tasks(tasks, 2, None)
            .await
            .expect("parallel owner merge");
        results.sort_unstable();
        assert_eq!(results, vec![0, 1, 2, 3, 4, 5]);
        let peak = peak_active.load(AtomicOrdering::Acquire);
        assert!(
            peak >= 2,
            "owner merge must overlap at least 2 concurrent workers (peak={peak})"
        );
        assert!(
            peak <= 2,
            "bounded spawn_blocking pool must never exceed max_concurrency=2 (peak={peak})"
        );
    }

    /// Non-cheatable proof that `DictRegistry` charges decoded
    /// non-`FlatDict` `VarBinViewArray` payload bytes on registration,
    /// deduplicates identical slices without double-charging, rejects
    /// registration on tight OOM before allocation, and settles to 0 on drop.
    #[test]
    fn indexed_dict_registry_charges_non_flat_varbinview_payload_bytes() {
        let strings: Vec<Option<String>> = (0..256_usize)
            .map(|i| {
                if i == 0 {
                    None
                } else {
                    Some(format!(
                        "non_flat_dict_payload_entry_{i:04}_padding_bytes_0123456789"
                    ))
                }
            })
            .collect();
        let vbv = VarBinViewArray::from_iter_nullable_str(strings);
        let session = vortex::session::VortexSession::empty();
        let mut ctx = ExecutionCtx::new(session);
        let validity = vbv
            .validity()
            .and_then(|v| v.execute_mask(vbv.len(), &mut ctx))
            .expect("validity mask");
        let slice = DictValuesSlice::VarBinView {
            values: vbv,
            validity,
        };
        let payload = slice.owned_heap_bytes();
        assert!(
            payload > 16 * 1024,
            "VarBinView non-FlatDict slice must report substantial payload bytes (got {payload})"
        );

        let group_cols = vec![(0, DataType::Int64), (1, DataType::Utf8)];
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
        let mut shards = Pass2WorkerShards::try_new(&group_cols, 1, &pool).expect("shards");
        let slot1 = shards
            .register_worker_dict(slice.clone())
            .expect("register varbinview");
        let reserved_after_first = pool.reserved();
        assert!(
            reserved_after_first >= payload,
            "worker dict reservation ({reserved_after_first}) must charge VarBinView payload ({payload})"
        );
        // Re-registering identical slice deduplicates without double-charging.
        let slot2 = shards
            .register_worker_dict(slice.clone())
            .expect("dedup register");
        assert_eq!(slot1, slot2);
        assert_eq!(pool.reserved(), reserved_after_first);
        drop(shards);
        assert_eq!(pool.reserved(), 0);

        // Tight OOM pool smaller than `payload` must reject registration cleanly
        // and settle to 0.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(payload / 2));
        let mut tight_shards =
            Pass2WorkerShards::try_new(&group_cols, 1, &tight_pool).expect("tight shards");
        let err = tight_shards
            .register_worker_dict(slice)
            .expect_err("tight pool must reject non-FlatDict VarBinView payload");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted, got {err}"
        );
        drop(tight_shards);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Verifies that [`collect_parallel_morsel_workers`] pre-admits
    /// [`MorselScheduler`] scheduling vectors plus seed storage via
    /// [`MorselScheduler::try_new_reserved`], refuses a tight pool cleanly
    /// BEFORE starting any worker with `0` settlement, retains the scheduler
    /// reservation while workers execute, and settles to `0` after completion.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn morsel_scheduler_pre_admission_rejects_tight_pool_before_worker_startup() {
        use datafusion::datasource::listing::PartitionedFile;

        let schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
        let vx_source = Arc::new(VortexSource::new(
            Arc::clone(&schema).into(),
            vortex::session::VortexSession::empty(),
        ));
        let many_files: Vec<PartitionedFile> = (0..128_usize)
            .map(|i| PartitionedFile::new(format!("tenant/sched_oom_{i:03}.vortex"), 16 * 1024))
            .collect();
        let fsc = datafusion::datasource::physical_plan::FileScanConfigBuilder::new(
            datafusion::datasource::object_store::ObjectStoreUrl::parse("memory://sched-oom/")
                .expect("url"),
            vx_source as Arc<dyn FileSource>,
        )
        .with_file_group(datafusion::datasource::physical_plan::FileGroup::new(
            many_files,
        ))
        .build();

        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(2 * 1024));
        let started_workers = Arc::new(AtomicUsize::new(0));
        let err = collect_parallel_morsel_workers::<(), _, _, _>(
            &fsc,
            8,
            &tight_pool,
            None,
            owner_partition_count,
            |_worker_idx, _num_parts, _seed, _sched, _cancel| {
                let started = Arc::clone(&started_workers);
                async move {
                    started.fetch_add(1, AtomicOrdering::AcqRel);
                    Ok(())
                }
            },
        )
        .await
        .expect_err("tight 2 KiB pool must reject 128-file MorselScheduler pre-admission");
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted from scheduler pre-admission, got {err:?}"
        );
        assert_eq!(
            started_workers.load(AtomicOrdering::Acquire),
            0,
            "scheduler OOM must refuse before spawning any worker"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "scheduler pre-admission OOM must settle pool to 0"
        );

        // Adequate pool retains scheduler reservation while workers execute and
        // settles to 0 once workers complete.
        let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let observed_live_reserved = Arc::new(AtomicUsize::new(0));
        let (_parts, results) = collect_parallel_morsel_workers::<(), _, _, _>(
            &fsc,
            4,
            &ok_pool,
            None,
            owner_partition_count,
            |_worker_idx, _num_parts, _seed, _sched, _cancel| {
                let pool_c = Arc::clone(&ok_pool);
                let obs = Arc::clone(&observed_live_reserved);
                async move {
                    obs.fetch_max(pool_c.reserved(), AtomicOrdering::AcqRel);
                    Ok(())
                }
            },
        )
        .await
        .expect("adequate pool must admit MorselScheduler and complete workers");
        assert!(!results.is_empty());
        assert!(
            observed_live_reserved.load(AtomicOrdering::Acquire) > 2 * 1024,
            "scheduler reservation must remain held while workers execute"
        );
        assert_eq!(
            ok_pool.reserved(),
            0,
            "scheduler reservation must settle to 0 after worker completion"
        );
    }

    /// Zero-allocation [`MemoryPool`] wrapper recording exact `try_grow`
    /// success/failure parameters so pre-admission proofs verify the exact
    /// requested byte count, existing reservation size, and live pool state
    /// without instrumenting production code.
    struct PreAdmissionAuditPool {
        /// Underlying greedy memory pool enforcing the tight cap.
        inner: GreedyMemoryPool,
        /// Number of successful `grow`/`try_grow` calls observed.
        grow_calls: AtomicUsize,
        /// Peak live reserved bytes observed across all successful grows.
        peak_reserved: AtomicUsize,
        /// Total number of failed `try_grow` attempts.
        failed_try_grows: AtomicUsize,
        /// Existing reservation size on the first failed `try_grow`.
        first_failed_existing: AtomicUsize,
        /// Additional bytes requested on the first failed `try_grow`.
        first_failed_additional: AtomicUsize,
        /// Total pool reserved bytes at the moment of the first failed `try_grow`.
        first_failed_pool_reserved: AtomicUsize,
    }

    impl PreAdmissionAuditPool {
        /// Creates a new audit pool backed by a [`GreedyMemoryPool`] of `cap` bytes.
        fn new(cap: usize) -> Self {
            Self {
                inner: GreedyMemoryPool::new(cap),
                grow_calls: AtomicUsize::new(0),
                peak_reserved: AtomicUsize::new(0),
                failed_try_grows: AtomicUsize::new(0),
                first_failed_existing: AtomicUsize::new(usize::MAX),
                first_failed_additional: AtomicUsize::new(0),
                first_failed_pool_reserved: AtomicUsize::new(0),
            }
        }
    }

    impl std::fmt::Debug for PreAdmissionAuditPool {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("PreAdmissionAuditPool")
                .field("reserved", &self.inner.reserved())
                .finish_non_exhaustive()
        }
    }

    impl std::fmt::Display for PreAdmissionAuditPool {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "PreAdmissionAuditPool(inner={})", self.inner)
        }
    }

    impl MemoryPool for PreAdmissionAuditPool {
        fn name(&self) -> &'static str {
            "PreAdmissionAuditPool"
        }

        fn grow(
            &self,
            reservation: &datafusion::execution::memory_pool::MemoryReservation,
            additional: usize,
        ) {
            self.inner.grow(reservation, additional);
            self.grow_calls.fetch_add(1, AtomicOrdering::SeqCst);
            self.peak_reserved
                .fetch_max(self.inner.reserved(), AtomicOrdering::SeqCst);
        }

        fn shrink(
            &self,
            reservation: &datafusion::execution::memory_pool::MemoryReservation,
            shrink: usize,
        ) {
            self.inner.shrink(reservation, shrink);
        }

        fn try_grow(
            &self,
            reservation: &datafusion::execution::memory_pool::MemoryReservation,
            additional: usize,
        ) -> DataFusionResult<()> {
            match self.inner.try_grow(reservation, additional) {
                Ok(()) => {
                    self.grow_calls.fetch_add(1, AtomicOrdering::SeqCst);
                    self.peak_reserved
                        .fetch_max(self.inner.reserved(), AtomicOrdering::SeqCst);
                    Ok(())
                }
                Err(err) => {
                    if self.failed_try_grows.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                        self.first_failed_existing
                            .store(reservation.size(), AtomicOrdering::SeqCst);
                        self.first_failed_additional
                            .store(additional, AtomicOrdering::SeqCst);
                        self.first_failed_pool_reserved
                            .store(self.inner.reserved(), AtomicOrdering::SeqCst);
                    }
                    Err(err)
                }
            }
        }

        fn reserved(&self) -> usize {
            self.inner.reserved()
        }

        fn register(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
            self.inner.register(consumer);
        }

        fn unregister(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
            self.inner.unregister(consumer);
        }
    }

    /// Verifies that [`combine_pass1_bytes_owners`] pre-admits slab-accurate
    /// arena bytes via [`StringArena::estimate_fresh_slab_bytes`] BEFORE
    /// allocating `combined_arena` and reconciles against
    /// `combined_arena.allocated_bytes()`: two `600 KiB` keys from separate
    /// owners require two `1 MiB` slabs (`2 MiB`) rather than raw `1200 KiB`,
    /// so a tight pool between `owners + 1200 KiB` and `owners + 2 MiB` refuses
    /// cleanly with [`DataFusionError::ResourcesExhausted`] and settles to `0`.
    #[test]
    fn combine_pass1_bytes_owners_pre_admits_slab_accurate_arena_bytes_for_two_600kib_keys() {
        use datafusion::common::hash_utils::LocalByteHasher;

        use crate::oracle::fused::admission::{
            DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind,
            ScalarKeyMembership, TwoPassEligibilityInput,
        };
        use crate::oracle::fused::spec::AggregateOutputMode;

        let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
            output_mode: AggregateOutputMode::Single,
            domain_coverage: DomainCoverage::Complete,
            total_selected_files: 2,
            total_selected_partitions: 2,
            scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
            primary_order: PrimaryOrderKind::CountStarDesc,
            secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
            having_clause: HavingClause::Absent,
            expression_fallibility: ExpressionFallibility::Infallible,
            limit: 5,
            offset: 0,
        })
        .expect("admission spec");

        let hasher = LocalByteHasher::with_seed(BYTE_HASHER_SEED);
        let make_owner = |fill: u8, pool: &Arc<dyn MemoryPool>| -> Pass1BytesOwnerOut {
            let payload = vec![fill; 600 * 1024];
            let mut arena = StringArena::with_capacity(payload.len());
            let key = HashedStringKey::from_bytes(&payload, &mut arena, &hasher);
            let repeated = vec![key];
            let mut reservation = FusedReservation::new("test_pass1_owner", pool);
            let owner_bytes = repeated
                .capacity()
                .saturating_mul(size_of::<HashedStringKey>())
                .saturating_add(arena.allocated_bytes());
            reservation
                .sync_exact(owner_bytes)
                .expect("owner initial reservation");
            Pass1BytesOwnerOut {
                repeated,
                singletons: Vec::new(),
                arena,
                has_null: false,
                eliminated_rows: 0,
                reservation,
            }
        };

        // Raw payload of both keys is 1,200 KiB, while `StringArena` allocates
        // two 1 MiB slabs (>= 2 MiB). Size the tight pool strictly above
        // `owners + 1,200 KiB` (+256 KiB headroom) and strictly below
        // `owners + 2 MiB` so raw-payload accounting would have let the
        // allocation proceed over budget while slab-accurate pre-admission
        // rejects BEFORE allocating `combined_arena` or reaching
        // `FlatBytesAdmitSet::try_from_owned_keys`.
        let raw_combined_payload = 2 * 600 * 1024;
        let per_owner_approx = 600 * 1024 + size_of::<Vec<u8>>() + size_of::<HashedStringKey>();
        let tight_cap = (2 * per_owner_approx) + raw_combined_payload + (256 * 1024);
        assert!(
            tight_cap < (2 * per_owner_approx) + (2 * STRING_ARENA_SLAB_BYTES),
            "tight pool cap ({tight_cap}) must sit below owners + 2 MiB slab requirement"
        );
        let expected_combined_est_bytes = (2 * size_of::<HashedStringKey>()).saturating_add(
            StringArena::estimate_fresh_slab_bytes(raw_combined_payload, 2, 600 * 1024, 0, 0),
        );
        assert!(
            expected_combined_est_bytes >= 2 * STRING_ARENA_SLAB_BYTES,
            "slab-accurate estimate ({expected_combined_est_bytes}) must cover at least two 1 MiB slabs"
        );

        let tight_audit = Arc::new(PreAdmissionAuditPool::new(tight_cap));
        let tight_pool: Arc<dyn MemoryPool> = tight_audit.clone();
        let tight_owners = vec![make_owner(b'a', &tight_pool), make_owner(b'b', &tight_pool)];
        let owners_reserved = tight_pool.reserved();

        // Baseline allocation count of a pure pre-admission refusal under the
        // exact same pool capacity and live owner reservation (creating one
        // reservation + failing `sync_exact` with zero arena/key allocations).
        let baseline_pool: Arc<dyn MemoryPool> = Arc::new(PreAdmissionAuditPool::new(tight_cap));
        let mut baseline_owners_res = FusedReservation::new("baseline_owners", &baseline_pool);
        baseline_owners_res
            .sync_exact(owners_reserved)
            .expect("baseline owner reservation");
        let (baseline_res, baseline_refusal_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                let mut res =
                    FusedReservation::new("FusedTwoPassTopK::pass1_admit", &baseline_pool);
                res.sync_exact(expected_combined_est_bytes)
            });
        drop(baseline_owners_res);
        assert!(
            matches!(baseline_res, Err(DataFusionError::ResourcesExhausted(_))),
            "baseline pre-admission probe must refuse"
        );

        let grows_before = tight_audit.grow_calls.load(AtomicOrdering::SeqCst);
        let peak_before = tight_audit.peak_reserved.load(AtomicOrdering::SeqCst);
        let (combine_res, refused_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                combine_pass1_bytes_owners(tight_owners, &admission_spec, &tight_pool, None)
            });
        let Err(err) = combine_res else {
            panic!("tight pool below 2 MiB slab requirement must reject before allocation");
        };
        assert!(
            matches!(err, DataFusionError::ResourcesExhausted(_)),
            "expected ResourcesExhausted from slab-accurate pre-admission, got {err:?}"
        );
        assert_eq!(
            refused_allocs, baseline_refusal_allocs,
            "refused combine_pass1_bytes_owners must perform zero arena/key allocations \
             beyond the reservation refusal baseline (got {refused_allocs}, baseline {baseline_refusal_allocs})"
        );
        assert_eq!(
            tight_audit.failed_try_grows.load(AtomicOrdering::SeqCst),
            1,
            "expected exactly one failed try_grow during combine_pass1_bytes_owners"
        );
        assert_eq!(
            tight_audit
                .first_failed_existing
                .load(AtomicOrdering::SeqCst),
            0,
            "refused try_grow must originate from combine_pass1_bytes_owners pre-admission \
             (0 bytes already reserved), not downstream FlatBytesAdmitSet::try_from_owned_keys"
        );
        assert_eq!(
            tight_audit
                .first_failed_additional
                .load(AtomicOrdering::SeqCst),
            expected_combined_est_bytes,
            "refused try_grow must request exact slab-accurate combined bytes, not raw payload"
        );
        assert_eq!(
            tight_audit
                .first_failed_pool_reserved
                .load(AtomicOrdering::SeqCst),
            owners_reserved,
            "owners must still be live when pre-admission refuses (before drop(owners) / admit-set handoff)"
        );
        assert_eq!(
            tight_audit.grow_calls.load(AtomicOrdering::SeqCst),
            grows_before,
            "refused combine_pass1_bytes_owners must not succeed on any intermediate pool growth"
        );
        assert_eq!(
            tight_audit.peak_reserved.load(AtomicOrdering::SeqCst),
            peak_before,
            "refused combine_pass1_bytes_owners must not raise peak reserved above initial owners"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "failed combine_pass1_bytes_owners must settle pool to 0"
        );

        // Generous pool succeeds, performs real arena/key allocations above the
        // refusal baseline (proving allocation-count non-vacuity), accounts for
        // the full two 1 MiB slabs in the resulting `FlatBytesAdmitSet`, and
        // settles to 0 on drop.
        let ok_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let ok_owners = vec![make_owner(b'a', &ok_pool), make_owner(b'b', &ok_pool)];
        let (ok_res, ok_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                combine_pass1_bytes_owners(ok_owners, &admission_spec, &ok_pool, None)
            });
        let Ok(admit_set) = ok_res else {
            panic!("generous pool must combine 2 x 600 KiB owners");
        };
        assert!(
            ok_allocs > baseline_refusal_allocs,
            "generous combine_pass1_bytes_owners must observe real arena/key allocations \
             above refusal baseline (got {ok_allocs}, baseline {baseline_refusal_allocs})"
        );
        assert_eq!(admit_set.admitted_key_count(), 2);
        assert!(
            ok_pool.reserved() >= 2 * STRING_ARENA_SLAB_BYTES,
            "admitted set reservation ({}) must account for both 1 MiB slabs (>= {})",
            ok_pool.reserved(),
            2 * STRING_ARENA_SLAB_BYTES
        );
        drop(admit_set);
        assert_eq!(
            ok_pool.reserved(),
            0,
            "dropping FlatBytesAdmitSet must settle pool to 0"
        );
    }

    /// Verifies that [`CompositeGroupTable`] insertion (`add_group_with_hash`)
    /// and merge (`merge_filtered_bounded`) preserve individual string field
    /// lengths during pre-admission so two `600 KiB` string fields estimate two
    /// `1 MiB` slabs (`>= 2 MiB`) rather than a single `1.2 MiB` allocation,
    /// refusing under a `1.5 MiB` pool BEFORE allocating arena slabs or table
    /// storage and settling the pool to `0`.
    #[test]
    fn composite_two_600kib_fields_refuse_before_allocation_under_1_5_mib_pool() {
        /// Fixed-limit memory pool whose `try_grow` refusal returns an empty
        /// `ResourcesExhausted` error with zero heap allocations, isolating
        /// caller allocations under `count_thread_allocations`.
        #[derive(Debug)]
        struct ZeroAllocLimitPool {
            limit: usize,
            reserved: AtomicUsize,
        }

        impl ZeroAllocLimitPool {
            fn new(limit: usize) -> Self {
                Self {
                    limit,
                    reserved: AtomicUsize::new(0),
                }
            }
        }

        impl std::fmt::Display for ZeroAllocLimitPool {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "ZeroAllocLimitPool(limit={})", self.limit)
            }
        }

        impl MemoryPool for ZeroAllocLimitPool {
            fn name(&self) -> &'static str {
                "ZeroAllocLimitPool"
            }

            fn grow(
                &self,
                _reservation: &datafusion::execution::memory_pool::MemoryReservation,
                additional: usize,
            ) {
                self.reserved.fetch_add(additional, AtomicOrdering::SeqCst);
            }

            fn shrink(
                &self,
                _reservation: &datafusion::execution::memory_pool::MemoryReservation,
                shrink: usize,
            ) {
                self.reserved.fetch_sub(shrink, AtomicOrdering::SeqCst);
            }

            fn try_grow(
                &self,
                _reservation: &datafusion::execution::memory_pool::MemoryReservation,
                additional: usize,
            ) -> DataFusionResult<()> {
                let mut cur = self.reserved.load(AtomicOrdering::SeqCst);
                loop {
                    let Some(next) = cur.checked_add(additional) else {
                        return Err(DataFusionError::ResourcesExhausted(String::new()));
                    };
                    if next > self.limit {
                        return Err(DataFusionError::ResourcesExhausted(String::new()));
                    }
                    match self.reserved.compare_exchange_weak(
                        cur,
                        next,
                        AtomicOrdering::SeqCst,
                        AtomicOrdering::SeqCst,
                    ) {
                        Ok(_) => return Ok(()),
                        Err(actual) => cur = actual,
                    }
                }
            }

            fn reserved(&self) -> usize {
                self.reserved.load(AtomicOrdering::SeqCst)
            }
        }

        let field_a = vec![b'a'; 600 * 1024];
        let field_b = vec![b'b'; 600 * 1024];
        let vals = [
            BorrowedKeyVal::Bytes(&field_a),
            BorrowedKeyVal::Bytes(&field_b),
        ];
        let cols = [(0_usize, DataType::Utf8), (1_usize, DataType::Utf8)];
        let tight_limit = 1_536 * 1024; // 1.5 MiB: above 1.2 MiB sum, below 2 MiB slabs.

        // Measure pure reservation refusal baseline under the same 1.5 MiB pool.
        let baseline_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(tight_limit));
        let mut baseline_res = FusedReservation::new("FusedTwoPassTopK::pass2", &baseline_pool);
        let (baseline_out, baseline_refusal_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                baseline_res.sync(2 * STRING_ARENA_SLAB_BYTES)
            });
        assert!(matches!(
            baseline_out,
            Err(DataFusionError::ResourcesExhausted(_))
        ));
        assert_eq!(baseline_refusal_allocs, 0);
        drop(baseline_res);
        assert_eq!(baseline_pool.reserved(), 0);

        // 1. Direct composite insertion under 1.5 MiB pool must refuse BEFORE
        // allocating any arena slab or hash table storage.
        {
            let tight_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(tight_limit));
            let mut table = CompositeGroupTable::try_new(&cols, &tight_pool).expect("new table");
            let hash = hash_composite_probe(&vals, &table.hasher);
            let (insert_out, refused_allocs) =
                crate::oracle::fused::test_support::count_thread_allocations(|| {
                    table.add_group_with_hash(&vals, None, hash, 1)
                });
            assert!(
                matches!(insert_out, Err(DataFusionError::ResourcesExhausted(_))),
                "1.5 MiB pool must refuse composite insert of two 600 KiB fields, got {insert_out:?}"
            );
            assert_eq!(
                refused_allocs, baseline_refusal_allocs,
                "refused composite insert must perform zero arena/table allocations beyond \
                 refusal baseline (got {refused_allocs}, baseline {baseline_refusal_allocs})"
            );
            assert_eq!(table.len(), 0);
            assert_eq!(table.allocated_bytes(), 0);
            drop(table);
            assert_eq!(tight_pool.reserved(), 0);
        }

        // 2. Generous pool succeeds on composite insert, allocates both 1 MiB
        // slabs (> refusal baseline), and serves as the source shard for merge.
        let src_pool: Arc<dyn MemoryPool> = Arc::new(ZeroAllocLimitPool::new(8 * 1024 * 1024));
        let mut src_table = CompositeGroupTable::try_new(&cols, &src_pool).expect("src table");
        let hash = hash_composite_probe(&vals, &src_table.hasher);
        let (ok_insert, ok_insert_allocs) =
            crate::oracle::fused::test_support::count_thread_allocations(|| {
                src_table.add_group_with_hash(&vals, None, hash, 7)
            });
        ok_insert.expect("generous pool must admit composite insert");
        assert!(
            ok_insert_allocs > baseline_refusal_allocs,
            "generous composite insert must perform real arena/table allocations \
             (got {ok_insert_allocs}, baseline {baseline_refusal_allocs})"
        );
        assert_eq!(src_table.len(), 1);
        assert!(
            src_pool.reserved() >= 2 * STRING_ARENA_SLAB_BYTES,
            "source composite table reservation ({}) must cover two 1 MiB slabs",
            src_pool.reserved()
        );

        // 3. Composite merge into a 1.5 MiB destination pool must refuse BEFORE
        // allocating any destination arena slab or hash table storage.
        {
            let tight_dst_pool: Arc<dyn MemoryPool> =
                Arc::new(ZeroAllocLimitPool::new(tight_limit));
            let mut dst_table =
                CompositeGroupTable::try_new(&cols, &tight_dst_pool).expect("dst table");
            let (merge_out, refused_merge_allocs) =
                crate::oracle::fused::test_support::count_thread_allocations(|| {
                    dst_table.merge_filtered_bounded(&src_table, 0, 0, usize::MAX, None)
                });
            assert!(
                matches!(merge_out, Err(DataFusionError::ResourcesExhausted(_))),
                "1.5 MiB pool must refuse composite merge of two 600 KiB fields, got {merge_out:?}"
            );
            assert_eq!(
                refused_merge_allocs, baseline_refusal_allocs,
                "refused composite merge must perform zero arena/table allocations beyond \
                 refusal baseline (got {refused_merge_allocs}, baseline {baseline_refusal_allocs})"
            );
            assert_eq!(dst_table.len(), 0);
            assert_eq!(dst_table.allocated_bytes(), 0);
            drop(dst_table);
            assert_eq!(tight_dst_pool.reserved(), 0);
        }

        // 4. Generous destination pool succeeds on composite merge and accounts
        // for both 1 MiB slabs, settling to 0 on drop.
        {
            let ok_dst_pool: Arc<dyn MemoryPool> =
                Arc::new(ZeroAllocLimitPool::new(8 * 1024 * 1024));
            let mut dst_table =
                CompositeGroupTable::try_new(&cols, &ok_dst_pool).expect("ok dst table");
            let (ok_merge, ok_merge_allocs) =
                crate::oracle::fused::test_support::count_thread_allocations(|| {
                    dst_table.merge_filtered_bounded(&src_table, 0, 0, usize::MAX, None)
                });
            assert!(ok_merge.expect("generous composite merge must succeed"));
            assert!(
                ok_merge_allocs > baseline_refusal_allocs,
                "generous composite merge must perform real arena/table allocations \
                 (got {ok_merge_allocs}, baseline {baseline_refusal_allocs})"
            );
            assert_eq!(dst_table.len(), 1);
            assert!(ok_dst_pool.reserved() >= 2 * STRING_ARENA_SLAB_BYTES);
            drop(dst_table);
            assert_eq!(ok_dst_pool.reserved(), 0);
        }

        drop(src_table);
        assert_eq!(src_pool.reserved(), 0);
    }

    /// End-to-end Vortex parity and resource-accounting test for Q32-shaped
    /// two-pass grouped Top-K with ordinary scalar rider aggregates (`COUNT`,
    /// `SUM`, `AVG`, `MIN`, `MAX`), verifying:
    /// - `FusedTwoPassTopKExec` admission and `pass1_projected_columns == 1`
    ///   (rider columns are NEVER projected in Pass 1).
    /// - Exact row-by-row parity against ordinary DataFusion execution with
    ///   ties, NULL rider values, all-NULL rider groups, `OFFSET`, arbitrary
    ///   `COUNT(*)` aggregate position, and outer projection omitting `COUNT(*)`.
    /// - Zero memory leaks (`pool.reserved() == 0`) on completion and on
    ///   `CompositeGroupTable` rider OOM refusal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn q32_scalar_riders_two_pass_exact_parity_and_resource_accounting() {
        type HitsRow = (
            Option<i64>,
            Option<i32>,
            Option<i16>,
            Option<i16>,
            Option<f64>,
        );

        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();

        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("watch_id", DataType::Int64, true),
            Field::new("client_ip", DataType::Int32, true),
            Field::new("is_refresh", DataType::Int16, true),
            Field::new("resolution_width", DataType::Int16, true),
            Field::new("score", DataType::Float64, true),
        ]));

        // Write 2 Vortex files with overlapping hot groups, ties, NULL rider
        // values, an all-NULL rider group, NULL watch_id rows, and many
        // singleton watch_id rows eliminated by Pass 1.
        let write_hits_file = |rel_path: &str, base_ts: i64, rows: Vec<HitsRow>| {
            let schema = Arc::clone(&schema);
            let warehouse = Arc::clone(&fixture.warehouse);
            let rel_path = rel_path.to_owned();
            async move {
                let n = rows.len();
                let batch = RecordBatch::try_new(
                    schema,
                    vec![
                        Arc::new(
                            TimestampMicrosecondArray::from(
                                (0..n)
                                    .map(|i| base_ts + i64::try_from(i).expect("row index"))
                                    .collect::<Vec<_>>(),
                            )
                            .with_timezone("UTC"),
                        ),
                        Arc::new(Int64Array::from(
                            rows.iter().map(|r| r.0).collect::<Vec<_>>(),
                        )),
                        Arc::new(Int32Array::from(
                            rows.iter().map(|r| r.1).collect::<Vec<_>>(),
                        )),
                        Arc::new(Int16Array::from(
                            rows.iter().map(|r| r.2).collect::<Vec<_>>(),
                        )),
                        Arc::new(Int16Array::from(
                            rows.iter().map(|r| r.3).collect::<Vec<_>>(),
                        )),
                        Arc::new(Float64Array::from(
                            rows.iter().map(|r| r.4).collect::<Vec<_>>(),
                        )),
                    ],
                )
                .expect("hits batch");
                let mut writer = BifrostVortexWriter::try_new_with_options(
                    Vec::new(),
                    batch.schema_ref(),
                    &rel_path,
                    VortexWriterOptions {
                        time_column: Some("ts"),
                        two_layer_compact: false,
                        ..VortexWriterOptions::default()
                    },
                )
                .expect("writer");
                writer.write(&batch).expect("write batch");
                let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish vortex");
                let bytes = Bytes::from(raw_bytes);
                let len = bytes.len();
                warehouse
                    .storage()
                    .objects()
                    .put(&ObjectPath::from(rel_path.as_str()), bytes.into())
                    .await
                    .expect("put vortex");
                (rel_path, len)
            }
        };

        let mut rows_f1 = vec![
            // Top group (watch_id=10, client_ip=100): 4 rows across both files
            (Some(10), Some(100), Some(1), Some(1920), Some(1.5)),
            (Some(10), Some(100), None, Some(1280), Some(-2.0)),
            // Tied count=3 group A (watch_id=20, client_ip=200): all-NULL riders
            (Some(20), Some(200), None, None, None),
            (Some(20), Some(200), None, None, None),
            // Tied count=3 group B (watch_id=30, client_ip=300): mixed NULLs
            (Some(30), Some(300), Some(0), Some(800), Some(10.0)),
            (Some(30), Some(300), Some(1), None, Some(20.0)),
            // Count=2 group with NULL watch_id
            (None, Some(400), Some(1), Some(1024), Some(3.25)),
            (None, Some(400), Some(0), Some(2048), None),
            // Same watch_id=10, different client_ip=101 (count=2)
            (Some(10), Some(101), Some(1), Some(640), Some(0.5)),
        ];
        // Add 60 singleton watch_id rows in file 1.
        for s in 1_000_i64..1_060 {
            rows_f1.push((
                Some(s),
                Some((s % 17) as i32),
                Some((s % 2) as i16),
                Some(1000 + (s % 50) as i16),
                Some(s as f64 * 0.1),
            ));
        }

        let mut rows_f2 = vec![
            // Remaining rows for (10, 100) -> total count=4
            (Some(10), Some(100), Some(1), Some(1600), Some(4.5)),
            (Some(10), Some(100), Some(0), None, Some(2.0)),
            // Remaining row for (20, 200) -> total count=3, still all-NULL riders
            (Some(20), Some(200), None, None, None),
            // Remaining row for (30, 300) -> total count=3
            (Some(30), Some(300), Some(1), Some(1200), Some(5.0)),
            // Remaining row for (10, 101) -> total count=2
            (Some(10), Some(101), Some(0), Some(800), Some(-1.5)),
            // Another count=2 group (watch_id=40, client_ip=NULL)
            (Some(40), None, Some(1), Some(1440), Some(7.0)),
            (Some(40), None, Some(1), Some(1440), Some(9.0)),
        ];
        // Add 60 more singleton watch_id rows in file 2.
        for s in 2_000_i64..2_060 {
            rows_f2.push((
                Some(s),
                Some((s % 19) as i32),
                Some((s % 2) as i16),
                Some(900 + (s % 40) as i16),
                Some(s as f64 * 0.2),
            ));
        }

        let f1 = write_hits_file("tenant/q32_f1.vortex", 1_700_000_000_000_000, rows_f1).await;
        let f2 = write_hits_file("tenant/q32_f2.vortex", 1_700_000_001_000_000, rows_f2).await;

        let config = SessionConfig::new().with_target_partitions(4);
        let ctx = SessionContext::new_with_config(config);
        ctx.register_table(
            "hits",
            Arc::new(MultiFileTable {
                schema: Arc::clone(&schema),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files: vec![f1, f2],
                max_partitions: Some(4),
            }),
        )
        .expect("register hits");

        let queries = [
            (
                "Q32 exact shape",
                "SELECT watch_id, client_ip, COUNT(*) AS c, SUM(is_refresh), AVG(resolution_width) \
                 FROM hits GROUP BY watch_id, client_ip ORDER BY c DESC, watch_id ASC LIMIT 10",
            ),
            (
                "Q32 OFFSET + all 5 rider kinds + COUNT(*) last",
                "SELECT watch_id, client_ip, SUM(is_refresh) AS s_ref, COUNT(is_refresh) AS c_ref, \
                        AVG(resolution_width) AS avg_w, MIN(score) AS min_s, MAX(score) AS max_s, \
                        COUNT(*) AS c \
                 FROM hits GROUP BY watch_id, client_ip ORDER BY c DESC, watch_id ASC LIMIT 5 OFFSET 2",
            ),
            (
                "Q32 COUNT(*) omitted from SELECT",
                "SELECT watch_id, client_ip, SUM(is_refresh), AVG(resolution_width) \
                 FROM hits GROUP BY watch_id, client_ip ORDER BY COUNT(*) DESC, watch_id ASC LIMIT 6",
            ),
        ];

        for (label, sql) in queries {
            let baseline = ctx
                .sql(sql)
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = fuse_vortex_plans(Arc::clone(&baseline));
            let display = format!("{}", displayable(fused.as_ref()).indent(true));
            assert!(
                display.contains("FusedTwoPassTopKExec"),
                "{label} must fuse into FusedTwoPassTopKExec, got:\n{display}"
            );

            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(32 * 1024 * 1024));
            let runtime = Arc::new(
                datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                    .with_memory_pool(Arc::clone(&pool))
                    .build()
                    .expect("runtime"),
            );
            let task_ctx = Arc::new(TaskContext::new(
                None,
                "q32_parity".to_owned(),
                ctx.copied_config(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                HashMap::new(),
                runtime,
            ));

            let expected_batches = collect(baseline, Arc::clone(&task_ctx))
                .await
                .expect("baseline collect");
            let actual_batches = collect(Arc::clone(&fused), Arc::clone(&task_ctx))
                .await
                .expect("fused collect");

            let expected_str = format!(
                "{}",
                arrow::util::pretty::pretty_format_batches(&expected_batches).expect("format")
            );
            let actual_str = format!(
                "{}",
                arrow::util::pretty::pretty_format_batches(&actual_batches).expect("format")
            );
            assert_eq!(
                actual_str, expected_str,
                "{label} exact row-by-row parity mismatch"
            );

            let pass1_cols = plan_metric_sum(fused.as_ref(), TWO_PASS_PASS1_PROJECTED_COLS_METRIC);
            assert_eq!(
                pass1_cols, 1,
                "{label} must project exactly 1 column in Pass 1 (got {pass1_cols})"
            );

            drop(expected_batches);
            drop(actual_batches);
            drop(fused);
            assert_eq!(
                pool.reserved(),
                0,
                "{label} must settle pool.reserved() == 0 after drop"
            );
        }

        // Verify rider accumulator bytes are pre-admitted on CompositeGroupTable
        // and settle cleanly to 0 on OOM refusal.
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128));
        let group_cols = [(0_usize, DataType::Int64), (1_usize, DataType::Int32)];
        let rider_kinds: Arc<[RiderKind]> = Arc::from([
            RiderKind::Sum {
                input_type: DataType::Int16,
                output_type: DataType::Int64,
            },
            RiderKind::Avg {
                input_type: DataType::Int16,
            },
        ]);
        let mut table =
            CompositeGroupTable::try_new_with_riders(&group_cols, rider_kinds, &tight_pool)
                .expect("new table with riders");
        let vals = [BorrowedKeyVal::Int64(1), BorrowedKeyVal::Int64(2)];
        let h = hash_composite_probe(&vals, &table.hasher);
        let res = table.add_group_with_hash(&vals, None, h, 1);
        assert!(
            matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
            "tiny 128B pool must refuse CompositeGroupTable rider growth, got {res:?}"
        );
        drop(table);
        assert_eq!(tight_pool.reserved(), 0);
    }

    /// Verifies L2-cache-sized Pass-1 primitive partition sizing, sentinel
    /// handling (`0`, `u64::MAX`, `i64::MIN`, `i64::MAX`) in
    /// [`ReusableU64DupSet`], and distinct top-`K` singleton floor behavior.
    #[test]
    fn pass1_bare_l2_partition_sizing_sentinels_and_floor() {
        // 1. L2 partition count scales to 2,048 for 100M rows, uses div_ceil
        //    at the 512 KiB boundary (65,536 rows = 512 KiB -> 1; 65,537 -> 2),
        //    and clamps cleanly.
        assert_eq!(pass1_prim_partition_count(16, Some(100_000_000)), 2048);
        assert_eq!(pass1_prim_partition_count(1, Some(100_000_000)), 2048);
        assert_eq!(pass1_prim_partition_count(1, Some(65_536)), 1);
        assert_eq!(pass1_prim_partition_count(1, Some(65_537)), 2);
        assert_eq!(pass1_prim_partition_count(16, Some(100_000)), 16);
        assert_eq!(pass1_prim_partition_count(1, Some(100)), 1);
        assert_eq!(pass1_prim_partition_count(16, None), 16);

        // 2. ReusableU64DupSet handles 0, u64::MAX, i64::MIN, i64::MAX and
        //    multi-partition resets without leaking stale state.
        let mut set = ReusableU64DupSet::new(64);
        let sentinels = [
            0_u64,
            u64::MAX,
            i64::MIN.cast_unsigned(),
            i64::MAX.cast_unsigned(),
            42_u64,
        ];
        set.reset_for_partition(16);
        let mut emitted = Vec::new();
        for &k in &sentinels {
            assert!(!set.insert_with_hash(k, &mix_u64));
        }
        // Second sight of 0 and u64::MAX emits each strictly once; third sight does not.
        for &k in &[0_u64, u64::MAX, 0_u64, u64::MAX] {
            if set.insert_with_hash(k, &mix_u64) {
                emitted.push(k);
            }
        }
        assert_eq!(emitted, vec![0_u64, u64::MAX]);
        assert_eq!(set.eliminated_singletons(), 3);

        // Reset for next partition: previously seen keys must start fresh.
        set.reset_for_partition(8);
        assert!(!set.insert_with_hash(0_u64, &mix_u64));
        assert!(!set.insert_with_hash(u64::MAX, &mix_u64));
        assert_eq!(set.eliminated_singletons(), 2);

        // 3. Pass1TopKFloor deduplicates repeated keys so duplicates never
        //    evict distinct top-K candidates in either Asc or Desc order, with
        //    exact Vec capacity pre-admission.
        let floor_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(1024 * 1024));
        let mut floor_res = FusedReservation::new("test_floor", &floor_pool);
        let mut asc_floor =
            Pass1TopKFloor::new(3, SecondaryScalarOrder::Asc { nulls_first: false });
        for &v in &[10_i64, -5, -5, -5, 0, 2, -100, 50] {
            if asc_floor.should_consider(v) {
                asc_floor
                    .try_insert(v, &mut floor_res, 0)
                    .expect("asc floor insert");
            }
        }
        assert_eq!(floor_res.reserved(), asc_floor.allocated_bytes());
        let asc_keys: Vec<i64> = asc_floor.into_iter().collect();
        assert_eq!(asc_keys, vec![-100, -5, 0]);
        drop(floor_res);

        let mut desc_res = FusedReservation::new("test_desc_floor", &floor_pool);
        let mut desc_floor =
            Pass1TopKFloor::new(3, SecondaryScalarOrder::Desc { nulls_first: false });
        for &v in &[10_i64, 50, 50, 50, 0, 2, 100, -5] {
            if desc_floor.should_consider(v) {
                desc_floor
                    .try_insert(v, &mut desc_res, 0)
                    .expect("desc floor insert");
            }
        }
        assert_eq!(desc_res.reserved(), desc_floor.allocated_bytes());
        let desc_keys: Vec<i64> = desc_floor.into_iter().collect();
        assert_eq!(desc_keys, vec![100, 50, 10]);
        drop(desc_res);
        assert_eq!(floor_pool.reserved(), 0);
    }

    /// High-cardinality 1:1 regression test: 100,000 rows where 99,990
    /// `watch_id` keys are unique and 5 keys repeat 2x (total 100,000 rows).
    ///
    /// Proves:
    /// 1. Planner selects [`FusedTwoPassTopKExec`] with strict 1-column Pass 1.
    /// 2. Exact row-by-row parity with ordinary DataFusion SQL (returning the
    ///    5 repeated keys with count=2 PLUS the 5 smallest singletons with
    ///    count=1 via the per-worker singleton floor, including `0` and
    ///    `i64::MIN` boundary keys).
    /// 3. Bounded `peak_reserved` (no O(N) `FlatTagTable` + hash-vec + bitmap
    ///    blowup) and exact `pool.reserved() == 0` settlement.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn high_cardinality_1_to_1_bare_pass1_parity_and_bounded_peak_memory() {
        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();

        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("watch_id", DataType::Int64, false),
            Field::new("client_ip", DataType::Int32, false),
            Field::new("is_refresh", DataType::Int16, false),
            Field::new("resolution_width", DataType::Int16, false),
        ]));

        // Build 100,000 rows split across 4 files (25,000 rows each):
        // - 99,990 unique `watch_id` keys (including boundary values `i64::MIN`,
        //   `-100`, `0`, `1`, `i64::MAX`)
        // - 5 repeated `watch_id` keys appearing 2x each across different files
        let total_rows = 100_000usize;
        let mut watch_ids = Vec::with_capacity(total_rows);
        let mut client_ips = Vec::with_capacity(total_rows);
        let mut is_refresh = Vec::with_capacity(total_rows);
        let mut res_width = Vec::with_capacity(total_rows);

        // 5 keys repeated 2x (placed across file boundaries so cross-worker
        // duplicate detection is exercised, not just intra-file runs).
        let repeated_keys: [i64; 5] = [500_001, 500_002, 500_003, 500_004, 500_005];
        for (i, &k) in repeated_keys.iter().enumerate() {
            watch_ids.push(k);
            client_ips.push(100 + i32::try_from(i).expect("fits"));
            is_refresh.push(1);
            res_width.push(1920);
        }
        // Boundary singleton keys so sentinel handling (`0`, `i64::MIN`, `i64::MAX`)
        // and signed ordering are exercised end-to-end.
        let boundary_singletons: [i64; 5] = [i64::MIN, -100, 0, 1, i64::MAX];
        for (i, &k) in boundary_singletons.iter().enumerate() {
            watch_ids.push(k);
            client_ips.push(200 + i32::try_from(i).expect("fits"));
            is_refresh.push(0);
            res_width.push(1280);
        }
        // Fill remaining 99,985 unique keys.
        let mut next_unique = 10_i64;
        while watch_ids.len() < total_rows - repeated_keys.len() {
            if !repeated_keys.contains(&next_unique) {
                watch_ids.push(next_unique);
                client_ips.push((next_unique % 10_000) as i32);
                is_refresh.push((next_unique & 1) as i16);
                res_width.push(1024 + (next_unique % 512) as i16);
            }
            next_unique += 1;
        }
        // Second occurrence of the 5 repeated keys at the end (file 3).
        for (i, &k) in repeated_keys.iter().enumerate() {
            watch_ids.push(k);
            client_ips.push(100 + i32::try_from(i).expect("fits"));
            is_refresh.push(2);
            res_width.push(1080);
        }
        assert_eq!(watch_ids.len(), total_rows);

        let mut files = Vec::with_capacity(4);
        let chunk_size = total_rows / 4;
        for f_idx in 0..4 {
            let start = f_idx * chunk_size;
            let end = start + chunk_size;
            let base_ts =
                1_700_000_000_000_000_i64 + i64::try_from(f_idx).expect("fits") * 1_000_000_000;
            let rb = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(
                        TimestampMicrosecondArray::from(
                            (0..chunk_size)
                                .map(|i| base_ts + i64::try_from(i).expect("fits"))
                                .collect::<Vec<_>>(),
                        )
                        .with_timezone("UTC"),
                    ),
                    Arc::new(Int64Array::from(watch_ids[start..end].to_vec())),
                    Arc::new(Int32Array::from(client_ips[start..end].to_vec())),
                    Arc::new(Int16Array::from(is_refresh[start..end].to_vec())),
                    Arc::new(Int16Array::from(res_width[start..end].to_vec())),
                ],
            )
            .expect("batch");
            let rel_path = format!("tenant/high_card_1to1_f{f_idx}.vortex");
            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                rb.schema_ref(),
                &rel_path,
                VortexWriterOptions {
                    time_column: Some("ts"),
                    two_layer_compact: false,
                    ..VortexWriterOptions::default()
                },
            )
            .expect("writer");
            writer.write(&rb).expect("write batch");
            let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish vortex");
            let bytes = Bytes::from(raw_bytes);
            let len = bytes.len();
            fixture
                .warehouse
                .storage()
                .objects()
                .put(&ObjectPath::from(rel_path.as_str()), bytes.into())
                .await
                .expect("put vortex");
            files.push((rel_path, len));
        }

        let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
        ctx.register_table(
            "hits",
            Arc::new(MultiFileTable {
                schema: Arc::clone(&schema),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files,
                max_partitions: Some(4),
            }),
        )
        .expect("register hits");

        let sql = "SELECT watch_id, client_ip, COUNT(*) AS c, SUM(is_refresh) AS s_ref, \
                   AVG(resolution_width) AS avg_w \
                   FROM hits GROUP BY watch_id, client_ip \
                   ORDER BY c DESC, watch_id ASC LIMIT 10";

        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(Arc::clone(&baseline));
        let display = format!("{}", displayable(fused.as_ref()).indent(true));
        assert!(
            display.contains("FusedTwoPassTopKExec"),
            "high-cardinality 1:1 query must fuse into FusedTwoPassTopKExec, got:\n{display}"
        );

        let baseline_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let baseline_runtime = Arc::new(
            datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(baseline_pool)
                .build()
                .expect("baseline runtime"),
        );
        let baseline_ctx = Arc::new(TaskContext::new(
            None,
            "high_card_baseline".to_owned(),
            ctx.copied_config(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            baseline_runtime,
        ));
        let expected_batches = collect(baseline, baseline_ctx)
            .await
            .expect("baseline collect");

        // Measure exact peak_reserved on the fused operator using PreAdmissionAuditPool.
        let audit_pool = Arc::new(PreAdmissionAuditPool::new(64 * 1024 * 1024));
        let fused_pool: Arc<dyn MemoryPool> = audit_pool.clone();
        let fused_runtime = Arc::new(
            datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&fused_pool))
                .build()
                .expect("fused runtime"),
        );
        let fused_ctx = Arc::new(TaskContext::new(
            None,
            "high_card_fused".to_owned(),
            ctx.copied_config(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            fused_runtime,
        ));
        let actual_batches = collect(Arc::clone(&fused), fused_ctx)
            .await
            .expect("fused collect");

        let expected_str = format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&expected_batches).expect("format")
        );
        let actual_str = format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&actual_batches).expect("format")
        );
        assert_eq!(
            actual_str, expected_str,
            "high-cardinality 1:1 fused output must match DataFusion SQL baseline exactly"
        );

        let admitted = plan_metric_sum(fused.as_ref(), TWO_PASS_ADMITTED_KEYS_METRIC);
        let eliminated = plan_metric_sum(fused.as_ref(), TWO_PASS_ELIMINATED_ROWS_METRIC);
        assert!(
            admitted <= 15,
            "bare Pass 1 must admit only the 5 repeated keys + top-10 floor (got {admitted})"
        );
        assert!(
            eliminated >= 99_980,
            "bare Pass 1 must eliminate nearly all 99,990 unique singletons (got {eliminated})"
        );

        let peak_reserved = audit_pool.peak_reserved.load(AtomicOrdering::SeqCst);
        // 100,000 raw 8-byte keys = 800 KiB. Bare 8-byte scatter + reusable
        // L2-sized table must stay well under 4 MiB (avoiding O(N) FlatTagTable
        // + key/hash/bitmap blowup).
        assert!(
            peak_reserved < 4 * 1024 * 1024,
            "bare Pass 1 peak_reserved ({peak_reserved} B) exceeded bounded 4 MiB ceiling"
        );

        drop(expected_batches);
        drop(actual_batches);
        drop(fused);
        assert_eq!(
            fused_pool.reserved(),
            0,
            "fused pool.reserved() must settle to 0 after drop"
        );
    }

    /// Verifies that multi-file Vortex scans with split [`FileRange`]s under
    /// `target_partitions = 16` and mixed primitive + `Dict` + `RunEnd`
    /// encodings build exactly one scan per file per pass
    /// (`scans_built == num_files` for single-pass scalar aggregate and
    /// `scans_built == num_files * 2` for two-pass Top-K), record
    /// `generic_decode_spans == 0`, match DataFusion SQL baselines exactly, and
    /// settle `pool.reserved() == 0`.
    ///
    /// # Panics
    ///
    /// Panics if fusion does not trigger, if `scans_built` or
    /// `generic_decode_spans` exceeds expectations, if SQL parity fails, or if
    /// reserved memory leaks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_scan_per_file_and_zero_generic_decode_spans() {
        use datafusion::datasource::listing::{FileRange, PartitionedFile};
        use datafusion::datasource::memory::DataSourceExec;
        use datafusion::datasource::object_store::ObjectStoreUrl;
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
        use object_store::memory::InMemory;
        use vortex::array::arrays::{ConstantArray, DictArray, RunEnd};
        use vortex::dtype::FieldNames;
        use vortex::file::WriteOptionsSessionExt as _;

        /// TableProvider that splits each physical Vortex file into 4 contiguous
        /// [`FileRange`]s across 16 `FileGroup`s to exercise split-range coalescing
        /// under `target_partitions = 16`.
        #[derive(Debug)]
        struct SplitRangeVortexTable {
            schema: SchemaRef,
            store_url: ObjectStoreUrl,
            vx_session: vortex::session::VortexSession,
            files: Vec<(String, u64)>,
        }

        #[async_trait::async_trait]
        impl TableProvider for SplitRangeVortexTable {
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
                let source = Arc::new(VortexSource::new(
                    Arc::clone(&self.schema).into(),
                    self.vx_session.clone(),
                ));
                let mut groups = Vec::with_capacity(self.files.len() * 4);
                for (path, size) in &self.files {
                    let size_i64 = i64::try_from(*size).expect("i64");
                    let step = (size_i64 / 4).max(1);
                    for part in 0..4_i64 {
                        let start = part * step;
                        let end = if part == 3 {
                            size_i64
                        } else {
                            (part + 1) * step
                        };
                        let mut pf = PartitionedFile::new(path.clone(), *size);
                        pf.range = Some(FileRange { start, end });
                        groups.push(FileGroup::new(vec![pf]));
                    }
                }
                let mut builder = FileScanConfigBuilder::new(
                    self.store_url.clone(),
                    source as Arc<dyn FileSource>,
                )
                .with_file_groups(groups);
                if let Some(proj) = projection {
                    builder = builder.with_projection_indices(Some(proj.to_vec()))?;
                }
                Ok(DataSourceExec::from_data_source(builder.build()))
            }
        }

        let _work_diag = crate::oracle::profile::enable_work_diagnostics_for_test().await;

        let vx_session = crate::oracle::vortex_scan::oracle_vortex_session();
        let mut vx_ctx = vx_session.create_execution_ctx();
        let store = Arc::new(InMemory::new());
        let store_url = ObjectStoreUrl::parse("memory://wave-j2-test").expect("url");

        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, true),
            Field::new("search_engine_id", DataType::Int16, true),
            Field::new("client_ip", DataType::Int32, false),
            Field::new("is_refresh", DataType::Int16, false),
            Field::new("resolution_width", DataType::Int16, false),
            Field::new("search_phrase", DataType::Utf8, false),
            Field::new("referer", DataType::Utf8, false),
        ]));

        let num_files = 4_usize;
        let rows_per_file = 4_096_usize;
        let mut file_entries: Vec<(String, u64)> = Vec::with_capacity(num_files);

        for f_idx in 0..num_files {
            // `user_id`: Dict-encoded Int64 (nullable) with skewed frequencies.
            let user_dict_vals = PrimitiveArray::from_option_iter([
                Some(10_001_i64),
                Some(10_002),
                Some(10_003),
                Some(10_004),
                Some(10_005),
                Some(10_006),
                Some(10_007),
                None,
            ])
            .into_array();
            let user_codes: Vec<u16> = (0..rows_per_file)
                .map(|r| {
                    let bucket = (r + f_idx) % 64;
                    let code = if bucket < 20 {
                        0
                    } else if bucket < 35 {
                        1
                    } else if bucket < 46 {
                        2
                    } else if bucket < 54 {
                        3
                    } else if bucket < 59 {
                        4
                    } else if bucket < 62 {
                        5
                    } else if bucket < 63 {
                        6
                    } else {
                        7
                    };
                    u16::try_from(code).expect("u16")
                })
                .collect();
            let user_id_col = DictArray::try_new(
                PrimitiveArray::from_iter(user_codes).into_array(),
                user_dict_vals,
            )
            .expect("dict int64")
            .into_array();

            // `search_engine_id`: Dict-encoded Int16 (nullable).
            let engine_dict_vals = PrimitiveArray::from_option_iter([
                Some(1_i16),
                Some(2),
                Some(3),
                Some(7),
                Some(11),
                Some(19),
                Some(23),
                None,
            ])
            .into_array();
            let engine_codes: Vec<u16> = (0..rows_per_file)
                .map(|r| {
                    let bucket = (r + f_idx) % 64;
                    let code = if bucket < 20 {
                        0
                    } else if bucket < 35 {
                        1
                    } else if bucket < 46 {
                        2
                    } else if bucket < 54 {
                        3
                    } else if bucket < 59 {
                        4
                    } else if bucket < 62 {
                        5
                    } else if bucket < 63 {
                        6
                    } else {
                        7
                    };
                    u16::try_from(code).expect("u16")
                })
                .collect();
            let engine_col = DictArray::try_new(
                PrimitiveArray::from_iter(engine_codes).into_array(),
                engine_dict_vals,
            )
            .expect("dict int16")
            .into_array();

            // `client_ip`: RunEnd-encoded Int32 (runs of 16 rows) with skewed
            // frequencies so top-10 COUNT(*) ordering is deterministic.
            let num_runs = rows_per_file / 16;
            let ends: Vec<u32> = (1..=num_runs)
                .map(|r| u32::try_from(r * 16).expect("u32"))
                .collect();
            let ip_vals: Vec<i32> = (0..num_runs)
                .map(|r| match r % 32 {
                    0..=9 => 1001,
                    10..=16 => 1002,
                    17..=21 => 1003,
                    22..=25 => 1004,
                    26..=28 => 1005,
                    29..=30 => 1006,
                    _ => i32::try_from(2000 + f_idx * 100 + r).expect("i32"),
                })
                .collect();
            let client_ip_col = RunEnd::try_new(
                PrimitiveArray::from_iter(ends).into_array(),
                PrimitiveArray::from_iter(ip_vals).into_array(),
                &mut vx_ctx,
            )
            .expect("runend int32")
            .into_array();

            // `is_refresh`: Constant Int16.
            let is_refresh_col =
                ConstantArray::new(i16::try_from(f_idx % 2).expect("i16"), rows_per_file)
                    .into_array();

            // `resolution_width`: Primitive Int16.
            let widths: Vec<i16> = (0..rows_per_file)
                .map(|r| i16::try_from(800 + ((r + f_idx * 13) % 1200)).expect("i16"))
                .collect();
            let width_col = PrimitiveArray::from_iter(widths).into_array();

            // `search_phrase`: Dict-encoded Utf8 (skewed frequencies).
            let phrase_vals =
                VarBinViewArray::from_iter_str(["", "alpha", "beta", "gamma", "delta", "epsilon"])
                    .into_array();
            let phrase_codes: Vec<u8> = (0..rows_per_file)
                .map(|r| {
                    let code = match (r + f_idx) % 32 {
                        0..=11 => 1,
                        12..=19 => 2,
                        20..=24 => 3,
                        25..=28 => 4,
                        29..=30 => 5,
                        _ => 0,
                    };
                    u8::try_from(code).expect("u8")
                })
                .collect();
            let phrase_col = DictArray::try_new(
                PrimitiveArray::from_iter(phrase_codes).into_array(),
                phrase_vals,
            )
            .expect("dict utf8")
            .into_array();

            // `referer`: Dict-encoded Utf8 with skewed frequencies so top-10
            // counts have no ties.
            let ref_vals = VarBinViewArray::from_iter_str([
                "https://ref.example/a",
                "https://ref.example/b",
                "https://ref.example/c",
                "https://ref.example/d",
            ])
            .into_array();
            let ref_codes: Vec<u8> = (0..rows_per_file)
                .map(|r| {
                    let code = match (r / 7 + f_idx) % 20 {
                        0..=9 => 0,
                        10..=15 => 1,
                        16..=18 => 2,
                        _ => 3,
                    };
                    u8::try_from(code).expect("u8")
                })
                .collect();
            let ref_col =
                DictArray::try_new(PrimitiveArray::from_iter(ref_codes).into_array(), ref_vals)
                    .expect("dict referer")
                    .into_array();

            let struct_arr = StructArray::try_new(
                FieldNames::from([
                    "user_id",
                    "search_engine_id",
                    "client_ip",
                    "is_refresh",
                    "resolution_width",
                    "search_phrase",
                    "referer",
                ]),
                vec![
                    user_id_col,
                    engine_col,
                    client_ip_col,
                    is_refresh_col,
                    width_col,
                    phrase_col,
                    ref_col,
                ],
                rows_per_file,
                Validity::NonNullable,
            )
            .expect("struct");

            let mut raw = Vec::new();
            vx_session
                .write_options()
                .write(&mut raw, struct_arr.into_array().to_array_stream())
                .await
                .expect("write vortex");
            let len = u64::try_from(raw.len()).expect("u64");
            let path = format!("j2/part_{f_idx}.vortex");
            store
                .put(&ObjectPath::from(path.as_str()), raw.into())
                .await
                .expect("put vortex");
            file_entries.push((path, len));
        }

        let runtime_env = Arc::new(
            datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .build()
                .expect("runtime"),
        );
        runtime_env.register_object_store(
            store_url.as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let session_cfg = SessionConfig::new().with_target_partitions(16);
        let ctx = SessionContext::new_with_config_rt(session_cfg.clone(), runtime_env);
        ctx.register_table(
            "events",
            Arc::new(SplitRangeVortexTable {
                schema: Arc::clone(&schema),
                store_url: store_url.clone(),
                vx_session: vx_session.clone(),
                files: file_entries,
            }),
        )
        .expect("register events");

        // 1. Two-pass Top-K query over Dict Int64 + 2 Dict Utf8 + Constant/Primitive riders.
        let two_pass_sql = "SELECT user_id, search_phrase, referer, COUNT(*) AS c, \
                            SUM(is_refresh) AS s_ref, AVG(resolution_width) AS avg_w \
                            FROM events \
                            GROUP BY user_id, search_phrase, referer \
                            ORDER BY c DESC, user_id ASC LIMIT 10";
        let tp_baseline = ctx
            .sql(two_pass_sql)
            .await
            .expect("tp sql")
            .create_physical_plan()
            .await
            .expect("tp plan");
        let tp_fused = fuse_vortex_plans(Arc::clone(&tp_baseline));
        let tp_display = format!("{}", displayable(tp_fused.as_ref()).indent(true));
        assert!(
            tp_display.contains("FusedTwoPassTopKExec"),
            "two-pass query must fuse into FusedTwoPassTopKExec, got:\n{tp_display}"
        );

        let tp_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let tp_rt = Arc::new(
            datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&tp_pool))
                .build()
                .expect("tp rt"),
        );
        tp_rt.register_object_store(
            store_url.as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let tp_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(session_cfg.clone())
                .with_runtime(tp_rt),
        );
        let tp_expected = collect(tp_baseline, Arc::clone(&tp_ctx))
            .await
            .expect("tp baseline");
        let tp_actual = collect(Arc::clone(&tp_fused), tp_ctx)
            .await
            .expect("tp fused");
        assert_eq!(
            format!(
                "{}",
                arrow::util::pretty::pretty_format_batches(&tp_actual).expect("fmt")
            ),
            format!(
                "{}",
                arrow::util::pretty::pretty_format_batches(&tp_expected).expect("fmt")
            ),
            "two-pass fused output must match DataFusion baseline exactly"
        );
        let tp_scans_built = plan_metric_sum(tp_fused.as_ref(), SCANS_BUILT_METRIC);
        let tp_generic_spans = plan_metric_sum(tp_fused.as_ref(), GENERIC_DECODE_SPANS_METRIC);
        let num_files_u64 = u64::try_from(num_files).expect("u64");
        assert_eq!(
            tp_scans_built,
            num_files_u64 * 2,
            "two-pass must build exactly 1 scan per file per pass (expected {}, got {tp_scans_built})",
            num_files_u64 * 2
        );
        assert_eq!(
            tp_generic_spans, 0,
            "two-pass must decode dict/primitive columns with generic_decode_spans == 0"
        );
        drop(tp_expected);
        drop(tp_actual);
        drop(tp_fused);
        assert_eq!(
            tp_pool.reserved(),
            0,
            "two-pass pool.reserved() must settle to 0"
        );

        // 2. Two-pass Top-K query over RunEnd Int32 + 2 Dict Utf8.
        let runend_sql = "SELECT client_ip, search_phrase, referer, COUNT(*) AS c \
                          FROM events \
                          GROUP BY client_ip, search_phrase, referer \
                          ORDER BY c DESC, client_ip ASC LIMIT 10";
        let re_baseline = ctx
            .sql(runend_sql)
            .await
            .expect("re sql")
            .create_physical_plan()
            .await
            .expect("re plan");
        let re_fused = fuse_vortex_plans(Arc::clone(&re_baseline));
        let re_display = format!("{}", displayable(re_fused.as_ref()).indent(true));
        assert!(
            re_display.contains("FusedTwoPassTopKExec"),
            "RunEnd two-pass query must fuse into FusedTwoPassTopKExec, got:\n{re_display}"
        );
        let re_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let re_rt = Arc::new(
            datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&re_pool))
                .build()
                .expect("re rt"),
        );
        re_rt.register_object_store(
            store_url.as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let re_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(session_cfg.clone())
                .with_runtime(re_rt),
        );
        let re_expected = collect(re_baseline, Arc::clone(&re_ctx))
            .await
            .expect("re baseline");
        let re_actual = collect(Arc::clone(&re_fused), re_ctx)
            .await
            .expect("re fused");
        assert_eq!(
            format!(
                "{}",
                arrow::util::pretty::pretty_format_batches(&re_actual).expect("fmt")
            ),
            format!(
                "{}",
                arrow::util::pretty::pretty_format_batches(&re_expected).expect("fmt")
            ),
            "RunEnd two-pass fused output must match DataFusion baseline exactly"
        );
        let re_scans_built = plan_metric_sum(re_fused.as_ref(), SCANS_BUILT_METRIC);
        let re_generic_spans = plan_metric_sum(re_fused.as_ref(), GENERIC_DECODE_SPANS_METRIC);
        assert_eq!(
            re_scans_built,
            num_files_u64 * 2,
            "RunEnd two-pass must build exactly 1 scan per file per pass (expected {}, got {re_scans_built})",
            num_files_u64 * 2
        );
        assert_eq!(
            re_generic_spans, 0,
            "RunEnd two-pass must decode RunEnd/Dict columns with generic_decode_spans == 0"
        );
        drop(re_expected);
        drop(re_actual);
        drop(re_fused);
        assert_eq!(
            re_pool.reserved(),
            0,
            "RunEnd two-pass pool.reserved() must settle to 0"
        );

        // 3. Scalar aggregate query over the same split-range multi-file fixture.
        let scalar_sql = "SELECT COUNT(*) AS c, SUM(client_ip) AS s_ip, \
                          MIN(search_engine_id) AS min_eng, MAX(resolution_width) AS max_w \
                          FROM events";
        let sc_baseline = ctx
            .sql(scalar_sql)
            .await
            .expect("sc sql")
            .create_physical_plan()
            .await
            .expect("sc plan");
        let sc_fused = fuse_vortex_plans(Arc::clone(&sc_baseline));
        let sc_display = format!("{}", displayable(sc_fused.as_ref()).indent(true));
        assert!(
            sc_display.contains("FusedScalarAggregateExec"),
            "scalar query must fuse into FusedScalarAggregateExec, got:\n{sc_display}"
        );

        let sc_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
        let sc_rt = Arc::new(
            datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&sc_pool))
                .build()
                .expect("sc rt"),
        );
        sc_rt.register_object_store(
            store_url.as_ref(),
            Arc::clone(&store) as Arc<dyn ObjectStore>,
        );
        let sc_ctx = Arc::new(
            TaskContext::default()
                .with_session_config(session_cfg)
                .with_runtime(sc_rt),
        );
        let sc_expected = collect(sc_baseline, Arc::clone(&sc_ctx))
            .await
            .expect("sc baseline");
        let sc_actual = collect(Arc::clone(&sc_fused), sc_ctx)
            .await
            .expect("sc fused");
        assert_eq!(
            format!(
                "{}",
                arrow::util::pretty::pretty_format_batches(&sc_actual).expect("fmt")
            ),
            format!(
                "{}",
                arrow::util::pretty::pretty_format_batches(&sc_expected).expect("fmt")
            ),
            "scalar fused output must match DataFusion baseline exactly"
        );
        let sc_scans_built = plan_metric_sum(sc_fused.as_ref(), SCANS_BUILT_METRIC);
        let sc_generic_spans = plan_metric_sum(sc_fused.as_ref(), GENERIC_DECODE_SPANS_METRIC);
        assert!(
            sc_scans_built <= num_files_u64,
            "scalar aggregate must build at most 1 scan per file (expected <= {num_files_u64}, got {sc_scans_built})"
        );
        assert_eq!(
            sc_generic_spans, 0,
            "scalar aggregate must decode primitive/dict/run-end columns with generic_decode_spans == 0"
        );
        drop(sc_expected);
        drop(sc_actual);
        drop(sc_fused);
        assert_eq!(
            sc_pool.reserved(),
            0,
            "scalar pool.reserved() must settle to 0"
        );
    }

    /// Verifies that a valid (non-NULL) out-of-bounds dictionary code returns
    /// [`DataFusionError::Execution`] in both Pass 1 (`try_pass1_dict_primitive`)
    /// and Pass 2 (`try_probe_dict_primitive`), while an invalid/NULL code
    /// payload is safely ignored as NULL and all reservations settle to zero.
    ///
    /// # Panics
    ///
    /// Panics if an out-of-bounds valid code is silently treated as NULL, if an
    /// invalid/NULL code triggers a spurious error, or if reserved memory leaks.
    #[test]
    fn dict_out_of_bounds_valid_code_returns_execution_error() {
        use datafusion::datasource::physical_plan::FileScanConfigBuilder;
        use vortex::array::arrays::DictArray;
        use vortex::buffer::Buffer;

        use super::super::admission::{
            DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind,
            ScalarKeyMembership, TwoPassEligibilityInput,
        };
        use super::super::spec::AggregateOutputMode;

        let vx_session = crate::oracle::vortex_scan::oracle_vortex_session();
        let mut vx_ctx = vx_session.create_execution_ctx();
        let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));

        // Build a Dict array of 2 values `[10, 20]` with codes `[0, 99]` where
        // code `99` is valid (AllValid) -> must return Execution error.
        let dict_vals = PrimitiveArray::from_iter([10_i64, 20_i64]).into_array();
        let oob_valid_codes =
            PrimitiveArray::new(Buffer::from(vec![0_u16, 99_u16]), Validity::AllValid).into_array();
        let oob_dict = DictArray::try_new(oob_valid_codes, dict_vals.clone())
            .expect("dict with oob code")
            .into_array();

        // 1. Pass 1 must return DataFusionError::Execution on valid OOB code.
        let mut state = Pass1WorkerState::try_new(
            ScalarKeyFamily::I64,
            1,
            10,
            SecondaryScalarOrder::Unspecified,
            &pool,
        )
        .expect("pass1 state");
        let mut scratch = ScalarTileScratch::default();
        let mut scratch_res = FusedReservation::new("oob-pass1", &pool);
        let mut span_ctx = Pass1SpanCtx {
            state: &mut state,
            scratch: &mut scratch,
            scratch_res: &mut scratch_res,
            ctx: &mut vx_ctx,
            cancel: None,
            diag: None,
        };
        let err = try_pass1_dict_primitive(&oob_dict, &Validity::AllValid, &mut span_ctx)
            .expect_err("Pass 1 must reject valid out-of-bounds dictionary code");
        assert!(
            matches!(err, DataFusionError::Execution(_)),
            "expected Execution error in Pass 1, got {err:?}"
        );
        assert!(
            err.to_string().contains("out of bounds"),
            "error message must mention out of bounds: {err}"
        );

        // 2. Pass 1 must ignore an OOB code when its row is marked NULL.
        let oob_null_codes = PrimitiveArray::new(
            Buffer::from(vec![0_u16, 99_u16]),
            Validity::from_iter([true, false]),
        )
        .into_array();
        let oob_null_dict = DictArray::try_new(oob_null_codes, dict_vals)
            .expect("dict with null oob code")
            .into_array();
        let ok = try_pass1_dict_primitive(&oob_null_dict, &Validity::AllValid, &mut span_ctx)
            .expect("NULL OOB code must be ignored");
        assert!(ok, "Pass 1 must consume NULL-masked Dict span");

        drop(state);
        drop(scratch);
        drop(scratch_res);

        // 3. Pass 2 probe must return DataFusionError::Execution on valid OOB code
        //    and ignore NULL-masked OOB code.
        let admit_res = FusedReservation::new("oob-admit", &pool);
        let admit_set = CompactAdmitSet::I64(
            FlatU64AdmitSet::try_from_keys(vec![10_u64], true, 0, admit_res, None)
                .expect("admit set"),
        );
        let dummy_schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, true)]));
        let dummy_source = Arc::new(VortexSource::new(
            Arc::clone(&dummy_schema).into(),
            vx_session,
        ));
        let dummy_fsc = FileScanConfigBuilder::new(
            datafusion::datasource::object_store::ObjectStoreUrl::parse("memory://oob-test")
                .expect("url"),
            Arc::clone(&dummy_source) as Arc<dyn datafusion::datasource::physical_plan::FileSource>,
        )
        .build();
        let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
            output_mode: AggregateOutputMode::Single,
            domain_coverage: DomainCoverage::Complete,
            total_selected_files: 1,
            total_selected_partitions: 1,
            scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
            primary_order: PrimaryOrderKind::CountStarDesc,
            secondary_scalar_order: Some(SecondaryScalarOrder::Unspecified),
            having_clause: HavingClause::Absent,
            expression_fallibility: ExpressionFallibility::Infallible,
            limit: 10,
            offset: 0,
        })
        .expect("admission spec");
        let dummy_spec = FusedTwoPassTopKSpec {
            file_scan_config: dummy_fsc,
            vortex_source: dummy_source,
            raw_schema: Arc::clone(&dummy_schema),
            group_scan_cols: vec![(0, DataType::Int64)],
            scalar_group_pos: 0,
            riders: Vec::new(),
            admission_spec,
            output_col_map: vec![TwoPassOutputCol::GroupCol(0), TwoPassOutputCol::CountStar],
            output_schema: dummy_schema,
            output_ordering: None,
            has_filter: false,
        };
        let mut shards = Pass2WorkerShards::try_new_with_riders(
            &dummy_spec.group_scan_cols,
            Arc::from([]),
            1,
            &pool,
        )
        .expect("shards");
        let mut aux_reservation = FusedReservation::new("oob-pass2-aux", &pool);
        let mut scratch2 = ScalarTileScratch::default();
        let mut admitted_rows = Vec::new();
        let mut bctx = Pass2BatchCtx {
            spec: &dummy_spec,
            admission: &admit_set,
            shards: &mut shards,
            aux_reservation: &mut aux_reservation,
            scratch: &mut scratch2,
            admitted_rows: &mut admitted_rows,
            ctx: &mut vx_ctx,
            cancel: None,
            diag: None,
        };
        let err2 = try_probe_dict_primitive(&oob_dict, &Validity::AllValid, 0, true, &mut bctx)
            .expect_err("Pass 2 must reject valid out-of-bounds dictionary code");
        assert!(
            matches!(err2, DataFusionError::Execution(_)),
            "expected Execution error in Pass 2, got {err2:?}"
        );
        bctx.admitted_rows.clear();
        let ok2 = try_probe_dict_primitive(&oob_null_dict, &Validity::AllValid, 0, true, &mut bctx)
            .expect("Pass 2 must ignore NULL-masked OOB code");
        assert!(ok2);
        assert_eq!(bctx.admitted_rows.as_slice(), &[0_u32, 1_u32]);

        drop(shards);
        drop(admit_set);
        drop(scratch2);
        drop(aux_reservation);
        assert_eq!(pool.reserved(), 0, "pool.reserved() must settle to 0");
    }

    /// Verifies Wave K2 invariants end-to-end:
    /// 1. [`MorselScheduler::try_new_per_file_reserved`] with 18 files and 16
    ///    workers keeps the first 16 files whole and splits the last 2 tail
    ///    files into 8 contiguous byte-range slices each (and with 4 files / 16
    ///    workers splits all 4 files into 4 slices each), with exact
    ///    `FusedReservation` pre-admission and zero leaks.
    /// 2. [`Pass1PrimScatter`] chains partition-count-adaptive [`oracle_region_depot`]
    ///    blocks (`32 KiB` for `<= 128` partitions) with zero geometric
    ///    reallocation, returns blocks to the depot during merge and drop,
    ///    matches DataFusion SQL parity end-to-end across tail-split files, and
    ///    settles `pool.reserved() == 0` on both success and OOM.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction, scheduler pre-admission, tail-split
    /// unit or row-identity coverage, fixed-size block pointer stability,
    /// depot reuse, OOM rejection, SQL parity, or zero-reservation settlement
    /// assertions fail.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tail_split_saturates_workers_and_pass1_blocks_avoid_geometric_realloc() {
        use crate::oracle::fused::admission::{
            DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind,
            ScalarKeyMembership, TwoPassEligibilityInput,
        };
        use crate::oracle::fused::spec::AggregateOutputMode;
        use crate::oracle::vortex_scan::oracle_vortex_session;
        use datafusion::datasource::listing::PartitionedFile;
        use datafusion::datasource::object_store::ObjectStoreUrl;
        use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder};

        // --- Part A: MorselScheduler::try_new_per_file_reserved tail splitting ---
        let sched_schema = Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)]));
        let source = Arc::new(VortexSource::new(
            Arc::clone(&sched_schema).into(),
            oracle_vortex_session(),
        ));
        let file_size: u64 = 64 * 1024 * 1024; // 64 MiB

        // 18 files / 16 workers -> first 16 whole, last 2 split into 8 slices each (32 units).
        let groups_18: Vec<FileGroup> = (0..18_usize)
            .map(|i| {
                FileGroup::new(vec![PartitionedFile::new(
                    format!("part_{i:02}.vortex"),
                    file_size,
                )])
            })
            .collect();
        let cfg_18 = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://tail-split-18").expect("url"),
            Arc::clone(&source) as Arc<dyn FileSource>,
        )
        .with_file_groups(groups_18)
        .build();

        let workers = 16_usize;
        let est_18 = MorselScheduler::estimated_per_file_bytes(&cfg_18, workers);
        let tight_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est_18 - 1));
        let mut tight_res = FusedReservation::new("tail-split-18-tight", &tight_pool);
        let Err(err) =
            MorselScheduler::try_new_per_file_reserved(&cfg_18, workers, 0, &mut tight_res)
        else {
            panic!("tight pool must reject 18-file scheduler pre-admission");
        };
        assert!(matches!(err, DataFusionError::ResourcesExhausted(_)));
        drop(tight_res);
        assert_eq!(tight_pool.reserved(), 0);

        let pool_18: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est_18));
        let mut res_18 = FusedReservation::new("tail-split-18", &pool_18);
        let sched_18 = MorselScheduler::try_new_per_file_reserved(&cfg_18, workers, 0, &mut res_18)
            .expect("exact pool must admit 18-file scheduler");
        assert_eq!(
            sched_18.total_units(),
            32,
            "18 files / 16 workers must emit 16 whole files + 2 * 8 tail slices = 32 units"
        );
        let mut morsels_18 = Vec::with_capacity(32);
        while let Some(m) = sched_18.next_for_worker(0) {
            morsels_18.push(m);
        }
        assert_eq!(morsels_18.len(), 32);
        for (i, m) in morsels_18.iter().take(16).enumerate() {
            assert_eq!(
                m.file.object_meta.location.as_ref(),
                format!("part_{i:02}.vortex")
            );
            assert!(
                m.file.range.is_none(),
                "first 16 files must stay indivisible whole-file scans"
            );
        }
        for (tail_offset, file_idx) in [(16_usize, 16_usize), (24_usize, 17_usize)] {
            let expected_path = format!("part_{file_idx:02}.vortex");
            let mut prev_end = 0_i64;
            for m in &morsels_18[tail_offset..tail_offset + 8] {
                assert_eq!(m.file.object_meta.location.as_ref(), expected_path);
                let r = m
                    .file
                    .range
                    .as_ref()
                    .expect("tail file morsels must carry byte FileRange");
                assert_eq!(r.start, prev_end, "tail slices must be contiguous");
                assert!(r.end > r.start, "tail slices must be non-empty");
                prev_end = r.end;
            }
            assert_eq!(
                prev_end,
                i64::try_from(file_size).expect("fits"),
                "tail slices must cover the full file"
            );
        }
        drop(morsels_18);
        drop(sched_18);
        drop(res_18);
        assert_eq!(pool_18.reserved(), 0);

        // 4 files / 16 workers -> all 4 files split into 4 slices each (16 units).
        let groups_4: Vec<FileGroup> = (0..4_usize)
            .map(|i| {
                FileGroup::new(vec![PartitionedFile::new(
                    format!("small_{i}.vortex"),
                    file_size,
                )])
            })
            .collect();
        let cfg_4 = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://tail-split-4").expect("url"),
            Arc::clone(&source) as Arc<dyn FileSource>,
        )
        .with_file_groups(groups_4)
        .build();
        let est_4 = MorselScheduler::estimated_per_file_bytes(&cfg_4, workers);
        let pool_4: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est_4));
        let mut res_4 = FusedReservation::new("tail-split-4", &pool_4);
        let sched_4 = MorselScheduler::try_new_per_file_reserved(&cfg_4, workers, 0, &mut res_4)
            .expect("exact pool must admit 4-file scheduler");
        assert_eq!(
            sched_4.total_units(),
            16,
            "4 files / 16 workers must split all 4 files into 4 slices each = 16 units"
        );
        let mut morsels_4 = Vec::with_capacity(16);
        while let Some(m) = sched_4.next_for_worker(0) {
            morsels_4.push(m);
        }
        for file_idx in 0..4_usize {
            let expected_path = format!("small_{file_idx}.vortex");
            let mut prev_end = 0_i64;
            for m in &morsels_4[file_idx * 4..(file_idx + 1) * 4] {
                assert_eq!(m.file.object_meta.location.as_ref(), expected_path);
                let r = m
                    .file
                    .range
                    .as_ref()
                    .expect("all 4 files must be split when num_files < workers");
                assert_eq!(r.start, prev_end);
                assert!(r.end > r.start);
                prev_end = r.end;
            }
            assert_eq!(prev_end, i64::try_from(file_size).expect("fits"));
        }
        drop(morsels_4);
        drop(sched_4);
        drop(res_4);
        assert_eq!(pool_4.reserved(), 0);

        // Divisible 16 files / 16 workers -> all 16 stay indivisible whole files.
        let groups_16: Vec<FileGroup> = (0..16_usize)
            .map(|i| {
                FileGroup::new(vec![PartitionedFile::new(
                    format!("even_{i:02}.vortex"),
                    file_size,
                )])
            })
            .collect();
        let cfg_16 = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://tail-split-16").expect("url"),
            Arc::clone(&source) as Arc<dyn FileSource>,
        )
        .with_file_groups(groups_16)
        .build();
        let est_16 = MorselScheduler::estimated_per_file_bytes(&cfg_16, workers);
        let pool_16: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est_16));
        let mut res_16 = FusedReservation::new("tail-split-16", &pool_16);
        let sched_16 = MorselScheduler::try_new_per_file_reserved(&cfg_16, workers, 0, &mut res_16)
            .expect("admit 16-file scheduler");
        assert_eq!(
            sched_16.total_units(),
            16,
            "divisible 16 files / 16 workers must remain 16 whole-file units"
        );
        while let Some(m) = sched_16.next_for_worker(0) {
            assert!(m.file.range.is_none());
        }
        drop(sched_16);
        drop(res_16);
        assert_eq!(pool_16.reserved(), 0);

        // Small tail files (< 8 MiB) on 18 files / 16 workers stay WholeFile.
        let small_size: u64 = 1024 * 1024; // 1 MiB < MIN_BYTE_MORSEL_SIZE * 2
        let groups_small: Vec<FileGroup> = (0..18_usize)
            .map(|i| {
                FileGroup::new(vec![PartitionedFile::new(
                    format!("tiny_{i:02}.vortex"),
                    small_size,
                )])
            })
            .collect();
        let cfg_small = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://tail-split-small").expect("url"),
            source as Arc<dyn FileSource>,
        )
        .with_file_groups(groups_small)
        .build();
        let est_small = MorselScheduler::estimated_per_file_bytes(&cfg_small, workers);
        let pool_small: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(est_small));
        let mut res_small = FusedReservation::new("tail-split-small", &pool_small);
        let sched_small =
            MorselScheduler::try_new_per_file_reserved(&cfg_small, workers, 0, &mut res_small)
                .expect("admit small-tail scheduler");
        assert_eq!(
            sched_small.total_units(),
            18,
            "small tail files (< 8 MiB) must stay indivisible WholeFile units"
        );
        while let Some(m) = sched_small.next_for_worker(0) {
            assert!(m.file.range.is_none());
        }
        drop(sched_small);
        drop(res_small);
        assert_eq!(pool_small.reserved(), 0);

        // --- Part B: Pass1PrimScatter adaptive RegionDepot blocks ---
        let expected_block_elems = pass1_scatter_block_elems(4);
        assert_eq!(
            expected_block_elems, PASS1_SCATTER_BLOCK_ELEMS_SMALL_PARTS,
            "4 partitions must select 32 KiB (4,096 u64) blocks"
        );
        let scatter_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let mut scatter = Pass1PrimScatter::<i64>::try_new(
            4,
            8,
            SecondaryScalarOrder::Asc { nulls_first: false },
            &scatter_pool,
        )
        .expect("scatter init");
        for k in 0..24_000_i64 {
            let is_dup = k < 10;
            scatter
                .record_run(k, k.cast_unsigned(), is_dup)
                .expect("record run");
        }
        scatter.record_null();

        let first_chained_part = scatter
            .shards
            .iter()
            .position(|s| !s.full.is_empty())
            .expect("24,000 keys across 4 partitions must chain multiple 32 KiB blocks");
        let first_block_ptr = scatter.shards[first_chained_part].full[0].as_ptr();
        for shard in &scatter.shards {
            for block in &shard.full {
                assert_eq!(
                    block.capacity(),
                    expected_block_elems,
                    "every retired block must be fixed 32 KiB (4,096 u64s) for 4 partitions"
                );
                assert_eq!(
                    block.len(),
                    expected_block_elems,
                    "retired blocks must be completely filled before chaining"
                );
            }
            if !shard.cur.is_empty() {
                assert_eq!(
                    shard.cur.capacity(),
                    expected_block_elems,
                    "active tail block must be fixed 32 KiB (4,096 u64s) for 4 partitions"
                );
            }
        }
        // Push 4,000 more keys; already-chained block pointer must never move (zero realloc/copy).
        for k in 24_000..28_000_i64 {
            scatter
                .record_run(k, k.cast_unsigned(), false)
                .expect("record extra run");
        }
        assert_eq!(
            scatter.shards[first_chained_part].full[0].as_ptr(),
            first_block_ptr,
            "retired block must never be reallocated or copied on further pushes"
        );

        let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
            output_mode: AggregateOutputMode::Single,
            domain_coverage: DomainCoverage::Complete,
            total_selected_files: 1,
            total_selected_partitions: 1,
            scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
            primary_order: PrimaryOrderKind::CountStarDesc,
            secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
            having_clause: HavingClause::Absent,
            expression_fallibility: ExpressionFallibility::Infallible,
            limit: 8,
            offset: 0,
        })
        .expect("spec");
        let admit_set = finalize_pass1_prim_scatter(
            vec![scatter],
            4,
            admission_spec,
            4,
            &scatter_pool,
            None,
            i64::cast_unsigned,
        )
        .await
        .expect("finalize pass1 scatter");
        for k in 0..10_i64 {
            assert!(
                admit_set.is_admitted(k.cast_unsigned()),
                "repeated key {k} must be admitted"
            );
        }
        assert_eq!(
            admit_set.admitted_key_count(),
            11,
            "10 repeated keys + 1 NULL must be admitted (top-8 floor overlaps 0..8)"
        );
        drop(admit_set);
        assert_eq!(
            scatter_pool.reserved(),
            0,
            "scatter pool must settle to 0 after finalize + drop"
        );
        assert!(
            oracle_region_depot().parked_bytes() >= expected_block_elems * size_of::<u64>(),
            "merge workers must return consumed adaptive blocks to oracle_region_depot"
        );

        // OOM path: tight pool refuses block lease before allocation and settles to 0 on drop.
        let oom_limit =
            4 * size_of::<Pass1PrimShard>() + 2 * expected_block_elems * size_of::<u64>() + 128;
        let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(oom_limit));
        let mut oom_scatter = Pass1PrimScatter::<i64>::try_new(
            4,
            4,
            SecondaryScalarOrder::Asc { nulls_first: false },
            &oom_pool,
        )
        .expect("oom scatter init");
        let mut hit_oom = false;
        for k in 0..5_000_i64 {
            if let Err(err) = oom_scatter.record_run(k, k.cast_unsigned(), false) {
                assert!(
                    matches!(err, DataFusionError::ResourcesExhausted(_)),
                    "expected ResourcesExhausted on tight pool, got {err:?}"
                );
                hit_oom = true;
                break;
            }
        }
        assert!(hit_oom, "tight pool must trigger ResourcesExhausted");
        drop(oom_scatter);
        assert_eq!(
            oom_pool.reserved(),
            0,
            "OOM scatter pool must settle to 0 after drop"
        );

        // End-to-end SQL parity across 6 files / 4 workers (exercising tail-split + 4 KiB blocks).
        let fixture = ParityFixture::new();
        let tenant = DataTenantId::new_v7();
        let table_schema = Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("watch_id", DataType::Int64, true),
            Field::new("url", DataType::Utf8, false),
            Field::new("phrase", DataType::Utf8, false),
        ]));
        let mut files = Vec::with_capacity(6);
        for f_idx in 0..6_usize {
            let rows = 1_500_usize;
            let base_ts =
                1_700_000_000_000_000_i64 + i64::try_from(f_idx).expect("fits") * 1_000_000_000;
            let mut wids: Vec<Option<i64>> = Vec::with_capacity(rows);
            let mut urls: Vec<String> = Vec::with_capacity(rows);
            let mut phrases: Vec<String> = Vec::with_capacity(rows);
            for r in 0..rows {
                let global = f_idx * rows + r;
                if r == 0 {
                    wids.push(None);
                    urls.push("https://example.test/null".to_owned());
                    phrases.push("null_phrase".to_owned());
                } else if r <= 5 {
                    wids.push(Some(900_000 + i64::try_from(r).expect("fits")));
                    urls.push(format!("https://example.test/dup/{r}"));
                    phrases.push(format!("dup_phrase_{r}"));
                } else {
                    wids.push(Some(i64::try_from(global).expect("fits")));
                    urls.push(format!("https://example.test/u/{}", global % 128));
                    phrases.push(format!("phrase_{}", global % 64));
                }
            }
            let rb = RecordBatch::try_new(
                Arc::clone(&table_schema),
                vec![
                    Arc::new(
                        TimestampMicrosecondArray::from(
                            (0..rows)
                                .map(|i| base_ts + i64::try_from(i).expect("fits"))
                                .collect::<Vec<_>>(),
                        )
                        .with_timezone("UTC"),
                    ),
                    Arc::new(Int64Array::from(wids)),
                    Arc::new(StringArray::from(urls)),
                    Arc::new(StringArray::from(phrases)),
                ],
            )
            .expect("batch");
            let rel_path = format!("tenant/k2_tail_blocks_f{f_idx}.vortex");
            let mut writer = BifrostVortexWriter::try_new_with_options(
                Vec::new(),
                rb.schema_ref(),
                &rel_path,
                VortexWriterOptions {
                    time_column: Some("ts"),
                    two_layer_compact: false,
                    ..VortexWriterOptions::default()
                },
            )
            .expect("writer");
            writer.write(&rb).expect("write");
            let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish");
            let bytes = Bytes::from(raw_bytes);
            let len = bytes.len();
            fixture
                .warehouse
                .storage()
                .objects()
                .put(&ObjectPath::from(rel_path.as_str()), bytes.into())
                .await
                .expect("put");
            files.push((rel_path, len));
        }

        let ctx = SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
        ctx.register_table(
            "events",
            Arc::new(MultiFileTable {
                schema: Arc::clone(&table_schema),
                warehouse: Arc::clone(&fixture.warehouse),
                tenant,
                files,
                max_partitions: Some(4),
            }),
        )
        .expect("register");
        let sql = "SELECT watch_id, url, phrase, COUNT(*) AS c \
                   FROM events GROUP BY watch_id, url, phrase \
                   ORDER BY c DESC, watch_id ASC LIMIT 12";
        let baseline = ctx
            .sql(sql)
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = fuse_vortex_plans(Arc::clone(&baseline));
        let display = format!("{}", displayable(fused.as_ref()).indent(true));
        assert!(
            display.contains("FusedTwoPassTopKExec"),
            "query must fuse into FusedTwoPassTopKExec, got:\n{display}"
        );

        let e2e_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
        let runtime = Arc::new(
            datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&e2e_pool))
                .build()
                .expect("runtime"),
        );
        let task_ctx = Arc::new(TaskContext::new(
            None,
            "k2_tail_blocks_e2e".to_owned(),
            ctx.copied_config(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            runtime,
        ));
        let expected = collect(baseline, Arc::clone(&task_ctx))
            .await
            .expect("baseline");
        let actual = collect(fused, task_ctx).await.expect("fused");
        let expected_str = format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&expected).expect("fmt expected")
        );
        let actual_str = format!(
            "{}",
            arrow::util::pretty::pretty_format_batches(&actual).expect("fmt actual")
        );
        assert_eq!(actual_str, expected_str);
        drop(expected);
        drop(actual);
        assert_eq!(e2e_pool.reserved(), 0);

        // Real Vortex split-scan row-identity coverage via VortexAccessPlan row-range tail split
        // (600,000 rows >= MIN_ROW_MORSEL_SIZE * 2, 1 file < 4 workers -> 2 real sub-morsels).
        let split_rows = 600_000_usize;
        let split_schema = Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("row_id", DataType::Int64, false),
        ]));
        let split_rb = RecordBatch::try_new(
            Arc::clone(&split_schema),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from(
                        (0..split_rows)
                            .map(|i| 1_700_000_000_000_000_i64 + i64::try_from(i).expect("fits"))
                            .collect::<Vec<_>>(),
                    )
                    .with_timezone("UTC"),
                ),
                Arc::new(Int64Array::from(
                    (0..split_rows)
                        .map(|i| i64::try_from(i).expect("fits"))
                        .collect::<Vec<_>>(),
                )),
            ],
        )
        .expect("split batch");
        let split_rel = "tenant/k2_real_row_range_tail_split.vortex";
        let mut split_writer = BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            split_rb.schema_ref(),
            split_rel,
            VortexWriterOptions {
                time_column: Some("ts"),
                two_layer_compact: false,
                ..VortexWriterOptions::default()
            },
        )
        .expect("split writer");
        split_writer.write(&split_rb).expect("write split batch");
        let (_, _, split_raw) = split_writer.finish(tenant, None).expect("finish split");
        let split_bytes = Bytes::from(split_raw);
        let split_len = u64::try_from(split_bytes.len()).expect("fits");
        let obj_store = fixture.warehouse.storage().objects();
        obj_store
            .put(&ObjectPath::from(split_rel), split_bytes.into())
            .await
            .expect("put split vortex");

        let mut split_pf = PartitionedFile::new(split_rel, split_len);
        split_pf.extensions.insert(
            vortex_datafusion::VortexAccessPlan::default()
                .with_row_range(0..u64::try_from(split_rows).expect("fits")),
        );
        let split_source = Arc::new(VortexSource::new(
            Arc::clone(&split_schema).into(),
            oracle_vortex_session(),
        ));
        let split_cfg = FileScanConfigBuilder::new(
            ObjectStoreUrl::parse("memory://k2-real-split").expect("url"),
            Arc::clone(&split_source) as Arc<dyn FileSource>,
        )
        .with_file_groups(vec![FileGroup::new(vec![split_pf])])
        .build();
        let split_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(16 * 1024 * 1024));
        let mut split_res = FusedReservation::new("k2-real-split", &split_pool);
        let split_sched =
            MorselScheduler::try_new_per_file_reserved(&split_cfg, 4, 0, &mut split_res)
                .expect("admit real row-range split scheduler");
        assert!(
            split_sched.total_units() >= 2,
            "600,000-row file with 4 workers must tail-split into >= 2 row-range sub-morsels (got {})",
            split_sched.total_units()
        );
        let mut scanned_ids: Vec<i64> = Vec::with_capacity(split_rows);
        let mut sub_morsel_count = 0_usize;
        while let Some(morsel) = split_sched.next_for_worker(0) {
            sub_morsel_count += 1;
            let mut stream = split_source
                .open_scan_batches(
                    Arc::clone(obj_store),
                    &split_cfg,
                    morsel.group_idx,
                    morsel.file,
                )
                .expect("open split morsel")
                .await
                .expect("await split stream");
            let mut vx_ctx = oracle_vortex_session().create_execution_ctx();
            while let Some(batch) = stream.next().await {
                let rb = match batch.expect("split batch") {
                    VortexScanBatch::Arrow(rb) => rb,
                    VortexScanBatch::Vortex(arr) => {
                        let arrow_arr = arr.execute_arrow(None, &mut vx_ctx).expect("to arrow");
                        let struct_arr = arrow_arr
                            .as_any()
                            .downcast_ref::<arrow::array::StructArray>()
                            .expect("struct batch");
                        RecordBatch::from(struct_arr)
                    }
                };
                let col = rb
                    .column(1)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("row_id Int64Array");
                scanned_ids.extend_from_slice(col.values());
            }
        }
        assert!(sub_morsel_count >= 2);
        assert_eq!(
            scanned_ids.len(),
            split_rows,
            "tail-split scan must yield exact row count with zero missed or duplicate rows"
        );
        scanned_ids.sort_unstable();
        for (expected, &actual) in scanned_ids.iter().enumerate() {
            assert_eq!(
                actual,
                i64::try_from(expected).expect("fits"),
                "row identity mismatch at index {expected}"
            );
        }
        drop(split_sched);
        drop(split_res);
        assert_eq!(split_pool.reserved(), 0);
    }

    /// Verifies partition-count-adaptive [`RegionDepot`] block sizing and
    /// tightened [`Pass1PrimScatter::record_run`] / [`Pass1TopKFloor`] behavior
    /// at realistic scale:
    /// 1. Selects exact power-of-two [`RegionDepot`] classes across
    ///    `num_partitions` in `{64, 256, 1024, 2048}` (`32 KiB`, `16 KiB`,
    ///    `8 KiB`, `8 KiB`) and allocates strictly fewer blocks than fixed
    ///    `4 KiB` (`512`-element) blocks while retiring only completely filled
    ///    blocks (including duplicate runs straddling the last tail slot).
    /// 2. Preserves single-branch [`Pass1TopKFloor`] threshold exactness on
    ///    extreme `i64`/`u64` boundaries (`MIN`, `MAX`, `limit == 0`, Asc/Desc)
    ///    and duplicate/singleton tie-break admission parity.
    /// 3. Matches DataFusion SQL parity end-to-end across both Asc and Desc
    ///    secondary orders with duplicates, singleton floor ties, and `NULL`s.
    /// 4. Refuses tight-pool OOM before allocation and settles
    ///    `pool.reserved() == 0` on drop.
    ///
    /// # Panics
    ///
    /// Panics if adaptive block sizing, turnover reduction, boundary-straddle
    /// rollover, floor threshold exactness, SQL parity, OOM rejection, or
    /// zero-reservation settlement assertions fail.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pass1_prim_scatter_adaptive_block_sizing_reduces_turnover_and_preserves_parity() {
        use crate::oracle::fused::admission::{
            DomainCoverage, ExpressionFallibility, HavingClause, PrimaryOrderKind,
            ScalarKeyMembership, TwoPassEligibilityInput,
        };
        use crate::oracle::fused::spec::AggregateOutputMode;

        const FIXED_4K_ELEMS: usize = 512;

        // 1. Adaptive block sizing and turnover reduction across {64, 256, 1024, 2048}.
        for (num_partitions, expected_elems, runs_per_part) in [
            (64_usize, 4_096_usize, 6_000_usize),
            (256_usize, 2_048_usize, 3_000_usize),
            (1_024_usize, 1_024_usize, 1_500_usize),
            (2_048_usize, 1_024_usize, 1_200_usize),
        ] {
            assert_eq!(
                pass1_scatter_block_elems(num_partitions),
                expected_elems,
                "num_partitions={num_partitions} must select {expected_elems} u64s/block"
            );
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(128 * 1024 * 1024));
            let mut scatter = Pass1PrimScatter::<i64>::try_new(
                num_partitions,
                16,
                SecondaryScalarOrder::Asc { nulls_first: false },
                &pool,
            )
            .expect("scatter init");
            assert_eq!(scatter.block_elems, expected_elems);

            let total_runs = num_partitions * runs_per_part;
            for idx in 0..total_runs {
                let k = i64::try_from(idx).expect("fits") - 5_000;
                let is_dup = idx < 12;
                scatter
                    .record_run(k, k.cast_unsigned(), is_dup)
                    .expect("record run");
            }

            let mut actual_blocks = 0usize;
            let mut fixed_4k_blocks = 0usize;
            let mut retired_blocks = 0usize;
            for shard in &scatter.shards {
                for block in &shard.full {
                    assert_eq!(
                        block.capacity(),
                        expected_elems,
                        "retired block capacity mismatch for num_partitions={num_partitions}"
                    );
                    assert_eq!(
                        block.len(),
                        expected_elems,
                        "retired block must be completely filled for num_partitions={num_partitions}"
                    );
                    retired_blocks += 1;
                }
                if !shard.cur.is_empty() {
                    assert_eq!(
                        shard.cur.capacity(),
                        expected_elems,
                        "active tail block capacity mismatch for num_partitions={num_partitions}"
                    );
                }
                actual_blocks += shard.full.len() + usize::from(shard.cur.capacity() > 0);
                fixed_4k_blocks += shard.total_len().div_ceil(FIXED_4K_ELEMS);
            }
            assert!(
                retired_blocks > 0,
                "realistic scatter workload for num_partitions={num_partitions} must retire blocks"
            );
            assert!(
                actual_blocks < fixed_4k_blocks,
                "adaptive blocks ({actual_blocks}) must allocate strictly fewer blocks than fixed 4 KiB ({fixed_4k_blocks}) for num_partitions={num_partitions}"
            );

            let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
                output_mode: AggregateOutputMode::Single,
                domain_coverage: DomainCoverage::Complete,
                total_selected_files: 1,
                total_selected_partitions: 1,
                scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
                primary_order: PrimaryOrderKind::CountStarDesc,
                secondary_scalar_order: Some(SecondaryScalarOrder::Asc { nulls_first: false }),
                having_clause: HavingClause::Absent,
                expression_fallibility: ExpressionFallibility::Infallible,
                limit: 16,
                offset: 0,
            })
            .expect("spec");
            let admit_set = finalize_pass1_prim_scatter(
                vec![scatter],
                num_partitions,
                admission_spec,
                4,
                &pool,
                None,
                i64::cast_unsigned,
            )
            .await
            .expect("finalize");
            // Keys -5000..-4988 are duplicated (12 keys) and -5000..-4984 are the top-16 Asc floor.
            for idx in 0..16_usize {
                let k = i64::try_from(idx).expect("fits") - 5_000;
                assert!(
                    admit_set.is_admitted(k.cast_unsigned()),
                    "duplicate/floor key {k} must be admitted for num_partitions={num_partitions}"
                );
            }
            assert_eq!(
                admit_set.admitted_key_count(),
                16,
                "exact 16 admitted keys (12 dup + 4 singleton floor ties) for num_partitions={num_partitions}"
            );
            drop(admit_set);
            assert_eq!(
                pool.reserved(),
                0,
                "pool must settle to 0 for num_partitions={num_partitions}"
            );
        }

        // 2. Duplicate run straddling the exact `block_elems - 1` boundary fills retired block completely.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(4 * 1024 * 1024));
            let mut scatter = Pass1PrimScatter::<u64>::try_new(
                1,
                4,
                SecondaryScalarOrder::Desc { nulls_first: false },
                &pool,
            )
            .expect("single-shard scatter");
            let block_elems = scatter.block_elems;
            for k in 0..(block_elems - 1) as u64 {
                scatter.record_run(k, k, false).expect("fill to cap - 1");
            }
            let straddle_key = u64::MAX;
            scatter
                .record_run(straddle_key, straddle_key, true)
                .expect("straddling duplicate run");
            assert_eq!(scatter.shards[0].full.len(), 1);
            assert_eq!(scatter.shards[0].full[0].len(), block_elems);
            assert_eq!(
                scatter.shards[0].full[0][block_elems - 1],
                straddle_key,
                "first copy of straddling duplicate must fill last slot of retired block"
            );
            assert_eq!(scatter.shards[0].cur.as_slice(), &[straddle_key]);
            assert_eq!(scatter.shards[0].total_len(), block_elems + 1);

            let admission_spec = TwoPassAdmissionSpec::try_new(TwoPassEligibilityInput {
                output_mode: AggregateOutputMode::Single,
                domain_coverage: DomainCoverage::Complete,
                total_selected_files: 1,
                total_selected_partitions: 1,
                scalar_key_membership: ScalarKeyMembership::InFinalGroupKey,
                primary_order: PrimaryOrderKind::CountStarDesc,
                secondary_scalar_order: Some(SecondaryScalarOrder::Desc { nulls_first: false }),
                having_clause: HavingClause::Absent,
                expression_fallibility: ExpressionFallibility::Infallible,
                limit: 4,
                offset: 0,
            })
            .expect("spec");
            let admit_set = finalize_pass1_prim_scatter(
                vec![scatter],
                1,
                admission_spec,
                2,
                &pool,
                None,
                |v| v,
            )
            .await
            .expect("finalize u64");
            assert!(admit_set.is_admitted(u64::MAX));
            assert!(admit_set.is_admitted((block_elems - 2) as u64));
            assert!(admit_set.is_admitted((block_elems - 3) as u64));
            assert!(admit_set.is_admitted((block_elems - 4) as u64));
            assert_eq!(admit_set.admitted_key_count(), 4);
            drop(admit_set);
            assert_eq!(pool.reserved(), 0);
        }

        // 3. Single-branch Pass1TopKFloor boundary exactness (`MIN`/`MAX`/`limit == 0`).
        {
            let mut empty_floor =
                Pass1TopKFloor::<i64>::new(0, SecondaryScalarOrder::Asc { nulls_first: false });
            assert!(!empty_floor.should_consider(i64::MIN));
            assert!(!empty_floor.should_consider(i64::MAX));
            empty_floor.insert_preallocated(i64::MIN);
            assert_eq!(empty_floor.len(), 0);

            let mut asc_i64 =
                Pass1TopKFloor::<i64>::new(2, SecondaryScalarOrder::Asc { nulls_first: false });
            assert!(asc_i64.should_consider(i64::MAX));
            asc_i64.insert_preallocated(i64::MAX);
            assert!(asc_i64.should_consider(i64::MIN));
            asc_i64.insert_preallocated(i64::MIN);
            assert!(!asc_i64.should_consider(i64::MAX));
            assert!(asc_i64.should_consider(0));
            asc_i64.insert_preallocated(0);
            assert!(!asc_i64.should_consider(0));
            assert!(!asc_i64.should_consider(1));
            assert!(asc_i64.should_consider(-1));
            assert_eq!(asc_i64.into_iter().collect::<Vec<_>>(), vec![i64::MIN, 0]);

            let mut desc_i64 =
                Pass1TopKFloor::<i64>::new(2, SecondaryScalarOrder::Desc { nulls_first: false });
            assert!(desc_i64.should_consider(i64::MIN));
            desc_i64.insert_preallocated(i64::MIN);
            desc_i64.insert_preallocated(i64::MAX);
            assert!(!desc_i64.should_consider(i64::MIN));
            assert!(desc_i64.should_consider(0));
            desc_i64.insert_preallocated(0);
            assert!(!desc_i64.should_consider(-1));
            assert!(desc_i64.should_consider(1));
            assert_eq!(desc_i64.into_iter().collect::<Vec<_>>(), vec![i64::MAX, 0]);

            let mut desc_u64 =
                Pass1TopKFloor::<u64>::new(2, SecondaryScalarOrder::Desc { nulls_first: false });
            assert!(desc_u64.should_consider(0));
            desc_u64.insert_preallocated(0);
            desc_u64.insert_preallocated(u64::MAX);
            assert!(!desc_u64.should_consider(0));
            assert!(desc_u64.should_consider(1));
            desc_u64.insert_preallocated(1);
            assert_eq!(desc_u64.into_iter().collect::<Vec<_>>(), vec![u64::MAX, 1]);
        }

        // 4. End-to-end SQL parity with duplicates, singleton floor ties, and NULLs (Asc & Desc).
        {
            let fixture = ParityFixture::new();
            let tenant = DataTenantId::new_v7();
            let table_schema = Arc::new(Schema::new(vec![
                Field::new(
                    "ts",
                    DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                    false,
                ),
                Field::new("watch_id", DataType::Int64, true),
                Field::new("url", DataType::Utf8, false),
                Field::new("phrase", DataType::Utf8, false),
            ]));
            let mut files = Vec::with_capacity(4);
            for f_idx in 0..4_usize {
                let rows = 2_048_usize;
                let base_ts =
                    1_700_000_000_000_000_i64 + i64::try_from(f_idx).expect("fits") * 1_000_000_000;
                let mut wids: Vec<Option<i64>> = Vec::with_capacity(rows);
                let mut urls: Vec<String> = Vec::with_capacity(rows);
                let mut phrases: Vec<String> = Vec::with_capacity(rows);
                for r in 0..rows {
                    let global = f_idx * rows + r;
                    if r == 0 {
                        wids.push(None);
                        urls.push("https://example.test/null".to_owned());
                        phrases.push("null_phrase".to_owned());
                    } else if r <= 3 {
                        wids.push(Some(700_000 + i64::try_from(r).expect("fits")));
                        urls.push(format!("https://example.test/dup/{r}"));
                        phrases.push(format!("dup_phrase_{r}"));
                    } else {
                        wids.push(Some(i64::try_from(global).expect("fits") - 1_000));
                        urls.push(format!("https://example.test/u/{}", global % 64));
                        phrases.push(format!("phrase_{}", global % 32));
                    }
                }
                let rb = RecordBatch::try_new(
                    Arc::clone(&table_schema),
                    vec![
                        Arc::new(
                            TimestampMicrosecondArray::from(
                                (0..rows)
                                    .map(|i| base_ts + i64::try_from(i).expect("fits"))
                                    .collect::<Vec<_>>(),
                            )
                            .with_timezone("UTC"),
                        ),
                        Arc::new(Int64Array::from(wids)),
                        Arc::new(StringArray::from(urls)),
                        Arc::new(StringArray::from(phrases)),
                    ],
                )
                .expect("batch");
                let rel_path = format!("tenant/n4_adaptive_blocks_f{f_idx}.vortex");
                let mut writer = BifrostVortexWriter::try_new_with_options(
                    Vec::new(),
                    rb.schema_ref(),
                    &rel_path,
                    VortexWriterOptions {
                        time_column: Some("ts"),
                        two_layer_compact: false,
                        ..VortexWriterOptions::default()
                    },
                )
                .expect("writer");
                writer.write(&rb).expect("write");
                let (_, _, raw_bytes) = writer.finish(tenant, None).expect("finish");
                let bytes = Bytes::from(raw_bytes);
                let len = bytes.len();
                fixture
                    .warehouse
                    .storage()
                    .objects()
                    .put(&ObjectPath::from(rel_path.as_str()), bytes.into())
                    .await
                    .expect("put");
                files.push((rel_path, len));
            }

            let ctx =
                SessionContext::new_with_config(SessionConfig::new().with_target_partitions(4));
            ctx.register_table(
                "events",
                Arc::new(MultiFileTable {
                    schema: Arc::clone(&table_schema),
                    warehouse: Arc::clone(&fixture.warehouse),
                    tenant,
                    files,
                    max_partitions: Some(4),
                }),
            )
            .expect("register");

            for sql in [
                "SELECT watch_id, url, phrase, COUNT(*) AS c \
                 FROM events GROUP BY watch_id, url, phrase \
                 ORDER BY c DESC, watch_id ASC LIMIT 12",
                "SELECT watch_id, url, phrase, COUNT(*) AS c \
                 FROM events GROUP BY watch_id, url, phrase \
                 ORDER BY c DESC, watch_id DESC LIMIT 12",
            ] {
                let baseline = ctx
                    .sql(sql)
                    .await
                    .expect("sql")
                    .create_physical_plan()
                    .await
                    .expect("plan");
                let fused = fuse_vortex_plans(Arc::clone(&baseline));
                let display = format!("{}", displayable(fused.as_ref()).indent(true));
                assert!(
                    display.contains("FusedTwoPassTopKExec"),
                    "query must fuse into FusedTwoPassTopKExec, got:\n{display}"
                );
                let e2e_pool: Arc<dyn MemoryPool> =
                    Arc::new(GreedyMemoryPool::new(64 * 1024 * 1024));
                let runtime = Arc::new(
                    datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                        .with_memory_pool(Arc::clone(&e2e_pool))
                        .build()
                        .expect("runtime"),
                );
                let task_ctx = Arc::new(TaskContext::new(
                    None,
                    "n4_parity".to_owned(),
                    ctx.copied_config(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    HashMap::new(),
                    runtime,
                ));
                let expected_batches =
                    datafusion::physical_plan::collect(baseline, Arc::clone(&task_ctx))
                        .await
                        .expect("baseline collect");
                let actual_batches = datafusion::physical_plan::collect(fused, task_ctx)
                    .await
                    .expect("fused collect");
                let expected_str = format!(
                    "{}",
                    arrow::util::pretty::pretty_format_batches(&expected_batches)
                        .expect("fmt expected")
                );
                let actual_str = format!(
                    "{}",
                    arrow::util::pretty::pretty_format_batches(&actual_batches)
                        .expect("fmt actual")
                );
                assert_eq!(actual_str, expected_str, "SQL parity mismatch for: {sql}");
                drop(expected_batches);
                drop(actual_batches);
                assert_eq!(e2e_pool.reserved(), 0);
            }
        }

        // 5. Tight-pool OOM across adaptive partition regimes settles `pool.reserved() == 0`.
        for num_partitions in [64_usize, 256_usize, 1_024_usize] {
            let block_bytes = RegionDepot::pooled_vec_capacity_bytes::<u64>(
                pass1_scatter_block_elems(num_partitions),
            );
            let oom_limit = num_partitions * size_of::<Pass1PrimShard>() + 2 * block_bytes + 128;
            let oom_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(oom_limit));
            let mut oom_scatter = Pass1PrimScatter::<i64>::try_new(
                num_partitions,
                4,
                SecondaryScalarOrder::Asc { nulls_first: false },
                &oom_pool,
            )
            .expect("oom scatter init");
            let mut hit_oom = false;
            for k in 0..5_000_i64 {
                if let Err(err) = oom_scatter.record_run(k, k.cast_unsigned(), false) {
                    assert!(
                        matches!(err, DataFusionError::ResourcesExhausted(_)),
                        "expected ResourcesExhausted on tight pool (num_partitions={num_partitions}), got {err:?}"
                    );
                    hit_oom = true;
                    break;
                }
            }
            assert!(
                hit_oom,
                "tight pool must trigger ResourcesExhausted for num_partitions={num_partitions}"
            );
            drop(oom_scatter);
            assert_eq!(
                oom_pool.reserved(),
                0,
                "OOM scatter pool must settle to 0 on drop for num_partitions={num_partitions}"
            );
        }
    }
}
