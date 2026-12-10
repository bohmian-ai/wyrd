//! [`FusedUnorderedLimitExec`]: unordered grouped `LIMIT K` physical operator
//! over [`VortexSource`].
//!
//! Executes in two phases over [`MorselScheduler`]:
//!
//! - **Phase A (Pilot):** scans just enough rows from the first morsel(s) to
//!   lock up to `K` distinct candidate groups, recording exact counts for every
//!   pilot-scanned row and handing any remaining batches of the pilot morsel
//!   plus all remaining morsels to Phase B with zero double-counting.
//! - **Phase B (Parallel completion):** fans out all remaining work across
//!   `W = target_partitions` [`tokio::task::JoinSet`] workers, each owning `K`
//!   local counters. When a fixed-width integer/temporal group column is
//!   present (e.g. `UserID` in `GROUP BY UserID, SearchPhrase LIMIT 10`),
//!   workers decode that column via [`PreparedPrimitive`] `<= 1,024`-row tiles
//!   and reject non-matching rows before touching or decoding secondary string
//!   columns; only fixed-key hits compare secondary columns by borrowing with
//!   zero per-row heap allocation.
//!
//! Emits [`super::unordered_limit::UNORDERED_LIMIT_LOCKED_GROUPS_METRIC`] ONLY
//! when [`super::work_diagnostics_enabled`] is `true`.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use arrow::array::{
    Array, ArrayRef, BinaryBuilder, BinaryViewBuilder, BooleanArray, BooleanBuilder, Date32Array,
    Date32Builder, Date64Array, Date64Builder, Int8Array, Int8Builder, Int16Array, Int16Builder,
    Int32Array, Int32Builder, Int64Array, Int64Builder, LargeBinaryBuilder, LargeStringBuilder,
    RecordBatch, StringBuilder, StringViewBuilder, TimestampMicrosecondArray,
    TimestampMicrosecondBuilder, TimestampMillisecondArray, TimestampMillisecondBuilder,
    TimestampNanosecondArray, TimestampNanosecondBuilder, TimestampSecondArray,
    TimestampSecondBuilder, UInt8Array, UInt8Builder, UInt16Array, UInt16Builder, UInt32Array,
    UInt32Builder, UInt64Array, UInt64Builder,
};
use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::config::ConfigOptions;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::datasource::source::DataSource as _;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::logical_expr::Operator;
use datafusion::object_store::ObjectStore;
use datafusion::physical_expr::expressions::{BinaryExpr, Column, IsNullExpr, Literal, in_list};
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::filter_pushdown::PushedDown;
use datafusion::physical_plan::metrics::{BaselineMetrics, ExecutionPlanMetricsSet, MetricsSet};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use datafusion::scalar::ScalarValue;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Chunked, Extension, Slice, Struct, StructArray};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, VortexSessionExecute as _};
use vortex::encodings::fastlanes::{
    FL_CHUNK_SIZE, FastLanesChunkUnpack, PreparedPrimitive, PrimitiveTileScratch, TileValidity,
};
use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};
use vortex_datafusion::{VortexScanBatch, VortexSource};

use super::distinct_exec::scan_batch_to_record_batch;
use super::memory::{
    CancelOnDropGuard, FusedReservation, RetainedBatchStream, abort_and_drain_join_set,
};
use super::top_k_scan::{
    SharedProbeDictCache, SpanProbeDictResolver, check_cancelled, prepared_primitive_aux_bytes,
    view_builder_ool_block_bytes,
};
use super::two_pass_exec::{CompositeKeyVal, TwoPassOutputCol, extract_composite_key_val};
use super::unordered_limit::record_unordered_limit_locked_groups;
use crate::oracle::vortex_engine::morsel::{Morsel, MorselScheduler};
use crate::oracle::vortex_engine::vector::{
    DecodedSegment, VortexColumn, peel_scan_batch, read_arrow_bytes,
};

/// Type alias for a boxed stream of [`VortexScanBatch`] items.
type VortexBatchStream = BoxStream<'static, DataFusionResult<VortexScanBatch>>;

/// Return payload of one parallel-escape grouping worker.
type EscapeWorkerResult =
    DataFusionResult<(HashMap<Vec<CompositeKeyVal>, i64>, usize, FusedReservation)>;

/// Maximum distinct primary fixed-key values checked via flat L1 linear scan
/// before switching to a hash set for O(1) lookup.
const LINEAR_PRIMARY_FILTER_MAX: usize = 32;

/// Maximum distinct non-null locked primary keys pushed into Phase B's
/// [`VortexSource`] `IN (...)` predicate so Bloom filters and `Zoned` bounds
/// skip non-matching granules before decoding.
const PHASE_B_PUSHDOWN_MAX_KEYS: usize = 1024;

/// Maximum number of pilot morsels scanned serially in Phase A before escaping
/// to parallel grouping when fewer than `LIMIT K` distinct groups are found.
const PILOT_MAX_MORSELS: usize = 1;

/// Maximum number of rows scanned serially in Phase A before escaping to
/// parallel grouping when fewer than `LIMIT K` distinct groups are found.
const PILOT_MAX_ROWS: usize = 65_536;

/// Row interval between cooperative cancellation checks inside CPU loops.
const CANCEL_POLL_ROW_MASK: usize = 0x3ff;

/// Immutable physical specification of one [`FusedUnorderedLimitExec`].
#[derive(Clone)]
pub(crate) struct FusedUnorderedLimitSpec {
    /// Underlying DataFusion file scan configuration.
    pub(crate) file_scan_config: FileScanConfig,
    /// Underlying Vortex file source carrying session, caches, and predicate.
    pub(crate) vortex_source: Arc<VortexSource>,
    /// Raw Arrow schema emitted by [`Self::vortex_source`].
    pub(crate) raw_schema: SchemaRef,
    /// `(raw_scan_col_idx, output_data_type)` for every `GROUP BY` column.
    pub(crate) group_scan_cols: Vec<(usize, DataType)>,
    /// Maximum number of distinct groups (`LIMIT K`) to lock and complete.
    pub(crate) limit: usize,
    /// Maps each output column in [`Self::output_schema`] to a group column or `COUNT(*)`.
    pub(crate) output_col_map: Vec<TwoPassOutputCol>,
    /// Exact Arrow output schema emitted by this operator.
    pub(crate) output_schema: SchemaRef,
    /// Whether [`Self::vortex_source`] carries a pushed-down filter predicate.
    pub(crate) has_filter: bool,
}

/// Fused unordered grouped `LIMIT K` physical operator over [`VortexSource`].
pub(crate) struct FusedUnorderedLimitExec {
    /// Immutable operator specification.
    spec: Arc<FusedUnorderedLimitSpec>,
    /// DataFusion physical plan properties (1 partition, final emission).
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry.
    metrics: ExecutionPlanMetricsSet,
}

impl FusedUnorderedLimitExec {
    /// Constructs a new [`FusedUnorderedLimitExec`] from `spec`.
    #[must_use]
    pub(crate) fn from_spec(spec: FusedUnorderedLimitSpec) -> Self {
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&spec.output_schema)),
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

impl Debug for FusedUnorderedLimitExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("FusedUnorderedLimitExec")
            .field("limit", &self.spec.limit)
            .field("group_cols", &self.spec.group_scan_cols.len())
            .field("has_filter", &self.spec.has_filter)
            .finish_non_exhaustive()
    }
}

impl DisplayAs for FusedUnorderedLimitExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "FusedUnorderedLimitExec: limit={}, group_cols={}, filter={}",
            self.spec.limit,
            self.spec.group_scan_cols.len(),
            self.spec.has_filter,
        )
    }
}

impl ExecutionPlan for FusedUnorderedLimitExec {
    fn name(&self) -> &'static str {
        "FusedUnorderedLimitExec"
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
                "FusedUnorderedLimitExec expected 0 children, got {}",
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
                "FusedUnorderedLimitExec partition {partition} out of bounds for 1 partition"
            )));
        }

        let schema = Arc::clone(&self.spec.output_schema);
        let spec = Arc::clone(&self.spec);
        let metrics = self.metrics.clone();
        let baseline = BaselineMetrics::new(&self.metrics, partition);

        let fut = async move {
            let _timer = baseline.elapsed_compute().timer();
            let (batch, reservation) =
                execute_unordered_limit(spec, context, &metrics, partition).await?;
            baseline.record_output(batch.num_rows());
            Ok((batch, reservation))
        };

        Ok(Box::pin(RetainedBatchStream::from_single_optional(
            schema, fut,
        )))
    }
}

/// Test-only execution instrumentation proving prepared-tile usage,
/// fixed-key-first secondary-column skip, and simultaneous parallel worker overlap.
#[cfg(test)]
#[derive(Default)]
struct PhaseBStats {
    /// Number of `<= 1,024`-row tiles scanned via [`PreparedPrimitive`].
    prepared_tiles: AtomicUsize,
    /// Number of rows rejected on the primary fixed key before touching secondary columns.
    rows_rejected_on_fixed_key: AtomicUsize,
    /// Number of rows where secondary columns were probed after a primary hit.
    secondary_probes: AtomicUsize,
    /// Number of spans where secondary columns were lazily peeled for a hit.
    secondary_spans_peeled: AtomicUsize,
    /// Current number of Phase B workers actively processing batches simultaneously.
    in_flight_workers: AtomicUsize,
    /// Peak simultaneous active Phase B workers observed during this execution.
    peak_concurrent_workers: AtomicUsize,
    /// Number of morsels popped serially during Phase A pilot discovery.
    pilot_morsels_scanned: AtomicUsize,
    /// `1` if Phase A escaped to parallel grouping after hitting its pilot budget.
    pilot_escaped: AtomicUsize,
    /// `1` if Phase B pushed a locked primary-key `IN (...)` / `IS NULL` predicate
    /// down into `VortexSource`.
    phase_b_predicate_pushed: AtomicUsize,
    /// Total rows received by Phase B workers from `VortexSource` streams.
    phase_b_rows_received: AtomicUsize,
}

/// RAII guard tracking simultaneous in-flight Phase B workers in tests.
#[cfg(test)]
struct ActiveWorkerGuard<'a> {
    /// Shared Phase B instrumentation counters updated on enter and drop.
    stats: &'a PhaseBStats,
}

#[cfg(test)]
impl<'a> ActiveWorkerGuard<'a> {
    /// Enters an active worker region and updates `peak_concurrent_workers`.
    fn enter(stats: &'a PhaseBStats) -> Self {
        let active = stats.in_flight_workers.fetch_add(1, AtomicOrdering::SeqCst) + 1;
        stats
            .peak_concurrent_workers
            .fetch_max(active, AtomicOrdering::SeqCst);
        Self { stats }
    }
}

#[cfg(test)]
impl Drop for ActiveWorkerGuard<'_> {
    fn drop(&mut self) {
        self.stats
            .in_flight_workers
            .fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

/// Width-specialized signed or unsigned primary fixed-key filter built from
/// the `K` pilot-locked groups so non-matching rows reject in registers before
/// touching secondary string columns.
enum PrimaryFixedFilter {
    /// Signed integer / temporal primary filter (`i8`/`i16`/`i32`/`i64`/`Date32`/`Date64`/`Timestamp`).
    Signed {
        /// Raw scan column index inside the Vortex/Arrow batch.
        scan_col: usize,
        /// Arrow data type of this primary column.
        dt: DataType,
        /// Distinct non-null locked values (tiny L1 slice when `<= 32`).
        values: Vec<i64>,
        /// Optional hash set when `values.len() > LINEAR_PRIMARY_FILTER_MAX`.
        hash_set: Option<HashSet<i64>>,
        /// Maps each locked `i64` value to the locked group indices sharing it.
        groups_by_val: HashMap<i64, Vec<usize>>,
        /// Locked group indices whose primary column is `NULL`.
        null_groups: Vec<usize>,
    },
    /// Unsigned integer primary filter (`u8`/`u16`/`u32`/`u64`).
    Unsigned {
        /// Raw scan column index inside the Vortex/Arrow batch.
        scan_col: usize,
        /// Arrow data type of this primary column.
        dt: DataType,
        /// Distinct non-null locked values (tiny L1 slice when `<= 32`).
        values: Vec<u64>,
        /// Optional hash set when `values.len() > LINEAR_PRIMARY_FILTER_MAX`.
        hash_set: Option<HashSet<u64>>,
        /// Maps each locked `u64` value to the locked group indices sharing it.
        groups_by_val: HashMap<u64, Vec<usize>>,
        /// Locked group indices whose primary column is `NULL`.
        null_groups: Vec<usize>,
    },
}

impl PrimaryFixedFilter {
    /// Returns the raw scan column index of the primary column.
    #[inline]
    fn scan_col(&self) -> usize {
        match self {
            Self::Signed { scan_col, .. } | Self::Unsigned { scan_col, .. } => *scan_col,
        }
    }

    /// Returns `true` when at least one locked group has `NULL` in the primary column.
    #[inline]
    fn has_null(&self) -> bool {
        match self {
            Self::Signed { null_groups, .. } | Self::Unsigned { null_groups, .. } => {
                !null_groups.is_empty()
            }
        }
    }

    /// Returns the locked group indices whose primary column is `NULL`.
    #[inline]
    fn null_groups(&self) -> &[usize] {
        match self {
            Self::Signed { null_groups, .. } | Self::Unsigned { null_groups, .. } => null_groups,
        }
    }

    /// Fast-path membership test for a signed value in registers/L1.
    #[inline]
    fn contains_i64(&self, v: i64) -> bool {
        match self {
            Self::Signed {
                values, hash_set, ..
            } => match hash_set {
                Some(hs) => hs.contains(&v),
                None => values.contains(&v),
            },
            Self::Unsigned { .. } => false,
        }
    }

    /// Fast-path membership test for an unsigned value in registers/L1.
    #[inline]
    fn contains_u64(&self, v: u64) -> bool {
        match self {
            Self::Unsigned {
                values, hash_set, ..
            } => match hash_set {
                Some(hs) => hs.contains(&v),
                None => values.contains(&v),
            },
            Self::Signed { .. } => false,
        }
    }

    /// Returns the locked group indices matching signed value `v`.
    #[inline]
    fn groups_for_i64(&self, v: i64) -> &[usize] {
        match self {
            Self::Signed { groups_by_val, .. } => groups_by_val.get(&v).map_or(&[], Vec::as_slice),
            Self::Unsigned { .. } => &[],
        }
    }

    /// Returns the locked group indices matching unsigned value `v`.
    #[inline]
    fn groups_for_u64(&self, v: u64) -> &[usize] {
        match self {
            Self::Unsigned { groups_by_val, .. } => {
                groups_by_val.get(&v).map_or(&[], Vec::as_slice)
            }
            Self::Signed { .. } => &[],
        }
    }
}

/// Immutable L1-resident matcher shared across all Phase B parallel workers.
struct LockedGroupMatcher {
    /// Group column `(raw_scan_col_idx, DataType)` specification.
    group_scan_cols: Vec<(usize, DataType)>,
    /// Locked candidate group keys (`K <= spec.limit`).
    locked_keys: Vec<Vec<CompositeKeyVal>>,
    /// Optional fixed-width primary column pre-filter (e.g. `UserID` on Q17).
    primary_fixed: Option<PrimaryFixedFilter>,
    /// Positions in `group_scan_cols` other than `primary_fixed` (empty when single-col fixed).
    secondary_positions: Vec<usize>,
    /// Raw scan column indices aligned with `secondary_positions`.
    secondary_scan_cols: Vec<usize>,
    /// Test-only execution proof counters.
    #[cfg(test)]
    stats: PhaseBStats,
}

impl LockedGroupMatcher {
    /// Builds a [`LockedGroupMatcher`] from `group_scan_cols` and the pilot's
    /// `locked_keys`.
    fn new(
        group_scan_cols: Vec<(usize, DataType)>,
        locked_keys: Vec<Vec<CompositeKeyVal>>,
    ) -> Self {
        let primary_pos = select_primary_fixed_col(&group_scan_cols);
        let primary_fixed = primary_pos.map(|pos| {
            let (scan_col, ref dt) = group_scan_cols[pos];
            build_primary_fixed_filter(pos, scan_col, dt, &locked_keys)
        });
        let mut secondary_positions = Vec::new();
        let mut secondary_scan_cols = Vec::new();
        for (pos, &(scan_col, _)) in group_scan_cols.iter().enumerate() {
            if primary_pos != Some(pos) {
                secondary_positions.push(pos);
                secondary_scan_cols.push(scan_col);
            }
        }
        Self {
            group_scan_cols,
            locked_keys,
            primary_fixed,
            secondary_positions,
            secondary_scan_cols,
            #[cfg(test)]
            stats: PhaseBStats::default(),
        }
    }

    /// Number of locked groups (`K`).
    #[inline]
    fn num_groups(&self) -> usize {
        self.locked_keys.len()
    }
}

/// Selects the widest prepared-eligible integer/temporal column in
/// `group_scan_cols` as the primary fixed-key rejection filter.
fn select_primary_fixed_col(group_scan_cols: &[(usize, DataType)]) -> Option<usize> {
    let mut best: Option<(usize, u8)> = None;
    for (pos, (_, dt)) in group_scan_cols.iter().enumerate() {
        let rank = match dt {
            DataType::Int64 | DataType::UInt64 | DataType::Date64 | DataType::Timestamp(_, _) => 4,
            DataType::Int32 | DataType::UInt32 | DataType::Date32 => 3,
            DataType::Int16 | DataType::UInt16 => 2,
            DataType::Int8 | DataType::UInt8 => 1,
            _ => 0,
        };
        if rank > best.map_or(0, |(_, r)| r) {
            best = Some((pos, rank));
        }
    }
    best.map(|(pos, _)| pos)
}

/// Builds a [`PrimaryFixedFilter`] from column `col_pos` of `locked_keys`.
fn build_primary_fixed_filter(
    col_pos: usize,
    scan_col: usize,
    dt: &DataType,
    locked_keys: &[Vec<CompositeKeyVal>],
) -> PrimaryFixedFilter {
    match dt {
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            let mut values: Vec<u64> = Vec::with_capacity(locked_keys.len());
            let mut groups_by_val: HashMap<u64, Vec<usize>> = HashMap::new();
            let mut null_groups: Vec<usize> = Vec::new();
            for (g, key) in locked_keys.iter().enumerate() {
                match key[col_pos] {
                    CompositeKeyVal::UInt64(v) => {
                        let entry = groups_by_val.entry(v).or_default();
                        if entry.is_empty() {
                            values.push(v);
                        }
                        entry.push(g);
                    }
                    CompositeKeyVal::Null => null_groups.push(g),
                    _ => {}
                }
            }
            let hash_set = (values.len() > LINEAR_PRIMARY_FILTER_MAX)
                .then(|| values.iter().copied().collect());
            PrimaryFixedFilter::Unsigned {
                scan_col,
                dt: dt.clone(),
                values,
                hash_set,
                groups_by_val,
                null_groups,
            }
        }
        _ => {
            let mut values: Vec<i64> = Vec::with_capacity(locked_keys.len());
            let mut groups_by_val: HashMap<i64, Vec<usize>> = HashMap::new();
            let mut null_groups: Vec<usize> = Vec::new();
            for (g, key) in locked_keys.iter().enumerate() {
                match key[col_pos] {
                    CompositeKeyVal::Int64(v) => {
                        let entry = groups_by_val.entry(v).or_default();
                        if entry.is_empty() {
                            values.push(v);
                        }
                        entry.push(g);
                    }
                    CompositeKeyVal::Null => null_groups.push(g),
                    _ => {}
                }
            }
            let hash_set = (values.len() > LINEAR_PRIMARY_FILTER_MAX)
                .then(|| values.iter().copied().collect());
            PrimaryFixedFilter::Signed {
                scan_col,
                dt: dt.clone(),
                values,
                hash_set,
                groups_by_val,
                null_groups,
            }
        }
    }
}

/// Reusable per-worker L1 tile scratch for the single active primary fixed-key
/// width.
enum PrimaryTileScratch {
    /// No integer/temporal primary filter active.
    None,
    /// Signed 8-bit integer tile scratch.
    I8(Box<PrimitiveTileScratch<i8>>),
    /// Signed 16-bit integer tile scratch.
    I16(Box<PrimitiveTileScratch<i16>>),
    /// Signed 32-bit integer / `Date32` tile scratch.
    I32(Box<PrimitiveTileScratch<i32>>),
    /// Signed 64-bit integer / `Date64` / `Timestamp` tile scratch.
    I64(Box<PrimitiveTileScratch<i64>>),
    /// Unsigned 8-bit integer tile scratch.
    U8(Box<PrimitiveTileScratch<u8>>),
    /// Unsigned 16-bit integer tile scratch.
    U16(Box<PrimitiveTileScratch<u16>>),
    /// Unsigned 32-bit integer tile scratch.
    U32(Box<PrimitiveTileScratch<u32>>),
    /// Unsigned 64-bit integer tile scratch.
    U64(Box<PrimitiveTileScratch<u64>>),
}

impl PrimaryTileScratch {
    /// Computes the exact heap bytes required by [`Self::for_filter`] without
    /// allocating, so workers can pre-admit scratch against [`FusedReservation`].
    fn required_bytes_for_filter(filter: Option<&PrimaryFixedFilter>) -> usize {
        let Some(f) = filter else {
            return 0;
        };
        let dt = match f {
            PrimaryFixedFilter::Signed { dt, .. } | PrimaryFixedFilter::Unsigned { dt, .. } => dt,
        };
        match dt {
            DataType::Int8 => size_of::<PrimitiveTileScratch<i8>>(),
            DataType::Int16 => size_of::<PrimitiveTileScratch<i16>>(),
            DataType::Int32 | DataType::Date32 => size_of::<PrimitiveTileScratch<i32>>(),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                size_of::<PrimitiveTileScratch<i64>>()
            }
            DataType::UInt8 => size_of::<PrimitiveTileScratch<u8>>(),
            DataType::UInt16 => size_of::<PrimitiveTileScratch<u16>>(),
            DataType::UInt32 => size_of::<PrimitiveTileScratch<u32>>(),
            DataType::UInt64 => size_of::<PrimitiveTileScratch<u64>>(),
            _ => 0,
        }
    }

    /// Pre-allocates the single tile scratch needed for `filter`.
    fn for_filter(filter: Option<&PrimaryFixedFilter>) -> Self {
        let Some(f) = filter else {
            return Self::None;
        };
        let dt = match f {
            PrimaryFixedFilter::Signed { dt, .. } | PrimaryFixedFilter::Unsigned { dt, .. } => dt,
        };
        match dt {
            DataType::Int8 => Self::I8(Box::default()),
            DataType::Int16 => Self::I16(Box::default()),
            DataType::Int32 | DataType::Date32 => Self::I32(Box::default()),
            DataType::Int64 | DataType::Date64 | DataType::Timestamp(_, _) => {
                Self::I64(Box::default())
            }
            DataType::UInt8 => Self::U8(Box::default()),
            DataType::UInt16 => Self::U16(Box::default()),
            DataType::UInt32 => Self::U32(Box::default()),
            DataType::UInt64 => Self::U64(Box::default()),
            _ => Self::None,
        }
    }
}

/// Probes [`PrimaryFixedFilter`] for a signed or unsigned primitive tile value
/// without duplicating signed and unsigned prepared-tile loops.
trait PrimaryFilterInt: Copy {
    /// Returns `true` when `self` matches any locked primary value in `filter`.
    fn matches_filter(self, filter: &PrimaryFixedFilter) -> bool;

    /// Returns the locked group indices matching `self` in `filter`.
    fn filter_groups(self, filter: &PrimaryFixedFilter) -> &[usize];
}

macro_rules! impl_primary_filter_signed {
    ($($t:ty),+ $(,)?) => {
        $(
            impl PrimaryFilterInt for $t {
                #[inline]
                fn matches_filter(self, filter: &PrimaryFixedFilter) -> bool {
                    filter.contains_i64(i64::from(self))
                }

                #[inline]
                fn filter_groups(self, filter: &PrimaryFixedFilter) -> &[usize] {
                    filter.groups_for_i64(i64::from(self))
                }
            }
        )+
    };
}

macro_rules! impl_primary_filter_unsigned {
    ($($t:ty),+ $(,)?) => {
        $(
            impl PrimaryFilterInt for $t {
                #[inline]
                fn matches_filter(self, filter: &PrimaryFixedFilter) -> bool {
                    filter.contains_u64(u64::from(self))
                }

                #[inline]
                fn filter_groups(self, filter: &PrimaryFixedFilter) -> &[usize] {
                    filter.groups_for_u64(u64::from(self))
                }
            }
        )+
    };
}

impl_primary_filter_signed!(i8, i16, i32, i64);
impl_primary_filter_unsigned!(u8, u16, u32, u64);

/// Computes exact total UTF-8/binary payload byte length for group column `pos`.
fn exact_group_varlen_bytes(rows: &[(Vec<CompositeKeyVal>, i64)], pos: usize) -> usize {
    rows.iter()
        .map(|(k, _)| match &k[pos] {
            CompositeKeyVal::Str(s) => s.len(),
            CompositeKeyVal::Bytes(b) => b.len(),
            _ => 0,
        })
        .sum()
}

/// Computes exact out-of-line payload bytes (`len > 12`) for `Utf8View` /
/// `BinaryView` group column `pos`.
fn exact_group_view_out_of_line_bytes(rows: &[(Vec<CompositeKeyVal>, i64)], pos: usize) -> usize {
    rows.iter()
        .map(|(k, _)| match &k[pos] {
            CompositeKeyVal::Str(s) if s.len() > 12 => s.len(),
            CompositeKeyVal::Bytes(b) if b.len() > 12 => b.len(),
            _ => 0,
        })
        .sum()
}

/// Estimates exact per-column Arrow output builder bytes for `rows` before
/// constructing output arrays (including repeated projected group columns,
/// offsets, validity bitmaps, and view buffers).
fn estimate_unordered_limit_output_bytes(
    rows: &[(Vec<CompositeKeyVal>, i64)],
    output_col_map: &[TwoPassOutputCol],
    output_schema: &SchemaRef,
) -> usize {
    let n = rows.len();
    let validity_bytes = n.div_ceil(8);
    let mut total = 0usize;
    for (out_idx, mapping) in output_col_map.iter().enumerate() {
        let col_bytes = match mapping {
            TwoPassOutputCol::CountStar => n.saturating_mul(size_of::<i64>()),
            TwoPassOutputCol::GroupCol(pos) => {
                let dt = output_schema.field(out_idx).data_type();
                match dt {
                    DataType::Utf8 | DataType::Binary => {
                        let data_bytes = exact_group_varlen_bytes(rows, *pos);
                        let offsets = n.saturating_add(1).saturating_mul(size_of::<i32>());
                        data_bytes
                            .saturating_add(offsets)
                            .saturating_add(validity_bytes)
                    }
                    DataType::LargeUtf8 | DataType::LargeBinary => {
                        let data_bytes = exact_group_varlen_bytes(rows, *pos);
                        let offsets = n.saturating_add(1).saturating_mul(size_of::<i64>());
                        data_bytes
                            .saturating_add(offsets)
                            .saturating_add(validity_bytes)
                    }
                    DataType::Utf8View | DataType::BinaryView => {
                        let ool = exact_group_view_out_of_line_bytes(rows, *pos);
                        let ool_block = view_builder_ool_block_bytes(ool);
                        n.saturating_mul(16)
                            .saturating_add(ool_block)
                            .saturating_add(validity_bytes)
                    }
                    DataType::Boolean => validity_bytes.saturating_mul(2),
                    other => {
                        let width = other.primitive_width().unwrap_or(8);
                        n.saturating_mul(width).saturating_add(validity_bytes)
                    }
                }
            }
        };
        total = total.saturating_add(col_bytes);
    }
    total
}

/// Emits one output group-key column using exact pre-admitted builder
/// capacities matching [`estimate_unordered_limit_output_bytes`].
///
/// # Errors
///
/// Returns [`DataFusionError`] on mismatched key variant or unsupported type.
fn emit_unordered_key_column(
    dt: &DataType,
    rows: &[(Vec<CompositeKeyVal>, i64)],
    pos: usize,
) -> DataFusionResult<ArrayRef> {
    let n = rows.len();
    /// Appends signed integer or temporal `CompositeKeyVal::Int64` keys into a
    /// pre-sized Arrow primitive builder.
    macro_rules! emit_signed {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::Int64(v) => b.append_value($conv(*v)),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched signed integer key value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    /// Appends unsigned integer `CompositeKeyVal::UInt64` keys into a
    /// pre-sized Arrow primitive builder.
    macro_rules! emit_unsigned {
        ($builder:expr, $conv:expr) => {{
            let mut b = $builder;
            for (k, _) in rows {
                match &k[pos] {
                    CompositeKeyVal::UInt64(v) => b.append_value($conv(*v)),
                    CompositeKeyVal::Null => b.append_null(),
                    other => {
                        return Err(DataFusionError::Internal(format!(
                            "mismatched unsigned integer key value: {other:?}"
                        )));
                    }
                }
            }
            Ok(Arc::new(b.finish()))
        }};
    }
    match dt {
        DataType::Utf8 => {
            let mut b = StringBuilder::with_capacity(n, exact_group_varlen_bytes(rows, pos));
            for (k, _) in rows {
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
            let mut b = LargeStringBuilder::with_capacity(n, exact_group_varlen_bytes(rows, pos));
            for (k, _) in rows {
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
            let ool_block =
                view_builder_ool_block_bytes(exact_group_view_out_of_line_bytes(rows, pos));
            let mut b = if let Ok(bs) = u32::try_from(ool_block)
                && bs > 0
            {
                StringViewBuilder::with_capacity(n).with_fixed_block_size(bs)
            } else {
                StringViewBuilder::with_capacity(n)
            };
            for (k, _) in rows {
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
            let mut b = BinaryBuilder::with_capacity(n, exact_group_varlen_bytes(rows, pos));
            for (k, _) in rows {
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
            let mut b = LargeBinaryBuilder::with_capacity(n, exact_group_varlen_bytes(rows, pos));
            for (k, _) in rows {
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
            let ool_block =
                view_builder_ool_block_bytes(exact_group_view_out_of_line_bytes(rows, pos));
            let mut b = if let Ok(bs) = u32::try_from(ool_block)
                && bs > 0
            {
                BinaryViewBuilder::with_capacity(n).with_fixed_block_size(bs)
            } else {
                BinaryViewBuilder::with_capacity(n)
            };
            for (k, _) in rows {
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
            let mut b = BooleanBuilder::with_capacity(n);
            for (k, _) in rows {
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
        DataType::Int8 => emit_signed!(Int8Builder::with_capacity(n), |v| i8::try_from(v)
            .unwrap_or(0)),
        DataType::Int16 => emit_signed!(Int16Builder::with_capacity(n), |v| i16::try_from(v)
            .unwrap_or(0)),
        DataType::Int32 => emit_signed!(Int32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Int64 => emit_signed!(Int64Builder::with_capacity(n), |v| v),
        DataType::Date32 => emit_signed!(Date32Builder::with_capacity(n), |v| i32::try_from(v)
            .unwrap_or(0)),
        DataType::Date64 => emit_signed!(Date64Builder::with_capacity(n), |v| v),
        DataType::Timestamp(TimeUnit::Second, tz) => emit_signed!(
            TimestampSecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v
        ),
        DataType::Timestamp(TimeUnit::Millisecond, tz) => emit_signed!(
            TimestampMillisecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v
        ),
        DataType::Timestamp(TimeUnit::Microsecond, tz) => emit_signed!(
            TimestampMicrosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v
        ),
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => emit_signed!(
            TimestampNanosecondBuilder::with_capacity(n).with_timezone_opt(tz.clone()),
            |v| v
        ),
        DataType::UInt8 => emit_unsigned!(UInt8Builder::with_capacity(n), |v| u8::try_from(v)
            .unwrap_or(0)),
        DataType::UInt16 => emit_unsigned!(UInt16Builder::with_capacity(n), |v| u16::try_from(v)
            .unwrap_or(0)),
        DataType::UInt32 => emit_unsigned!(UInt32Builder::with_capacity(n), |v| u32::try_from(v)
            .unwrap_or(0)),
        DataType::UInt64 => emit_unsigned!(UInt64Builder::with_capacity(n), |v| v),
        other => super::two_pass_exec::emit_key_column(other, rows, pos),
    }
}

/// Unwraps outer `vortex.shared` wrappers on `array`.
fn unwrap_shared(mut array: VortexArrayRef) -> VortexArrayRef {
    while let Some(shared) = array.as_opt::<Shared>() {
        array = shared.current_array_ref().clone();
    }
    array
}

/// Unwraps primitive-backed `vortex.ext` wrappers (e.g. `Date32`, `Date64`,
/// `Timestamp`) to their underlying primitive integer storage array.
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

/// Recursively peels `vortex.shared`, `vortex.slice`, and `vortex.chunked`
/// wrappers over `offset..offset + len` without copying data.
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

/// Slices a [`Validity`] to `start..start + len` without allocating for
/// `NonNullable`, `AllValid`, or `AllInvalid`.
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

/// Compares row `row` of an Arrow column against `target` by borrowing with
/// zero heap allocation.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] if `dt` is unsupported or does not
/// match `array`.
#[inline]
fn arrow_col_row_eq_key_val(
    array: &dyn Array,
    dt: &DataType,
    row: usize,
    target: &CompositeKeyVal,
) -> DataFusionResult<bool> {
    if array.is_null(row) {
        return Ok(matches!(target, CompositeKeyVal::Null));
    }
    match target {
        CompositeKeyVal::Null => Ok(false),
        CompositeKeyVal::Bool(expected) => {
            let a = array
                .as_any()
                .downcast_ref::<BooleanArray>()
                .ok_or_else(|| DataFusionError::Execution("expected BooleanArray".to_owned()))?;
            Ok(a.value(row) == *expected)
        }
        CompositeKeyVal::Int64(expected) => {
            let actual = read_arrow_i64(array, dt, row)?;
            Ok(actual == *expected)
        }
        CompositeKeyVal::UInt64(expected) => {
            let actual = read_arrow_u64(array, dt, row)?;
            Ok(actual == *expected)
        }
        CompositeKeyVal::Str(expected) => {
            let Some(actual) = read_arrow_bytes(array, row) else {
                return Ok(false);
            };
            Ok(actual == expected.as_bytes())
        }
        CompositeKeyVal::Bytes(expected) => {
            let Some(actual) = read_arrow_bytes(array, row) else {
                return Ok(false);
            };
            Ok(actual == expected.as_slice())
        }
    }
}

/// Reads a non-null signed integer / temporal value from `array` at `row`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on type mismatch.
#[inline]
fn read_arrow_i64(array: &dyn Array, dt: &DataType, row: usize) -> DataFusionResult<i64> {
    match dt {
        DataType::Int8 => array
            .as_any()
            .downcast_ref::<Int8Array>()
            .map(|a| i64::from(a.value(row))),
        DataType::Int16 => array
            .as_any()
            .downcast_ref::<Int16Array>()
            .map(|a| i64::from(a.value(row))),
        DataType::Int32 => array
            .as_any()
            .downcast_ref::<Int32Array>()
            .map(|a| i64::from(a.value(row))),
        DataType::Int64 => array
            .as_any()
            .downcast_ref::<Int64Array>()
            .map(|a| a.value(row)),
        DataType::Date32 => array
            .as_any()
            .downcast_ref::<Date32Array>()
            .map(|a| i64::from(a.value(row))),
        DataType::Date64 => array
            .as_any()
            .downcast_ref::<Date64Array>()
            .map(|a| a.value(row)),
        DataType::Timestamp(TimeUnit::Second, _) => array
            .as_any()
            .downcast_ref::<TimestampSecondArray>()
            .map(|a| a.value(row)),
        DataType::Timestamp(TimeUnit::Millisecond, _) => array
            .as_any()
            .downcast_ref::<TimestampMillisecondArray>()
            .map(|a| a.value(row)),
        DataType::Timestamp(TimeUnit::Microsecond, _) => array
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .map(|a| a.value(row)),
        DataType::Timestamp(TimeUnit::Nanosecond, _) => array
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .map(|a| a.value(row)),
        _ => None,
    }
    .ok_or_else(|| {
        DataFusionError::Execution(format!(
            "unexpected Arrow array type {:?} for signed key type {dt:?}",
            array.data_type()
        ))
    })
}

/// Reads a non-null unsigned integer value from `array` at `row`.
///
/// # Errors
///
/// Returns [`DataFusionError::Execution`] on type mismatch.
#[inline]
fn read_arrow_u64(array: &dyn Array, dt: &DataType, row: usize) -> DataFusionResult<u64> {
    match dt {
        DataType::UInt8 => array
            .as_any()
            .downcast_ref::<UInt8Array>()
            .map(|a| u64::from(a.value(row))),
        DataType::UInt16 => array
            .as_any()
            .downcast_ref::<UInt16Array>()
            .map(|a| u64::from(a.value(row))),
        DataType::UInt32 => array
            .as_any()
            .downcast_ref::<UInt32Array>()
            .map(|a| u64::from(a.value(row))),
        DataType::UInt64 => array
            .as_any()
            .downcast_ref::<UInt64Array>()
            .map(|a| a.value(row)),
        _ => None,
    }
    .ok_or_else(|| {
        DataFusionError::Execution(format!(
            "unexpected Arrow array type {:?} for unsigned key type {dt:?}",
            array.data_type()
        ))
    })
}

/// Compares row `row` of a peeled [`VortexColumn`] against `target` by
/// borrowing without allocating owned `String` or `Vec<CompositeKeyVal>`.
///
/// # Errors
///
/// Returns [`DataFusionError`] if Vortex dictionary or scalar decoding fails.
#[inline]
fn vortex_col_row_eq_key_val(
    col: &VortexColumn,
    dt: &DataType,
    row: usize,
    target: &CompositeKeyVal,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<bool> {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Date32
        | DataType::Date64
        | DataType::Timestamp(_, _) => {
            let val = resolver.read_i64(col, row, ctx)?;
            Ok(match (val, target) {
                (None, CompositeKeyVal::Null) => true,
                (Some(a), CompositeKeyVal::Int64(b)) => a == *b,
                _ => false,
            })
        }
        DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64 => {
            let val = resolver.read_u64(col, row, ctx)?;
            Ok(match (val, target) {
                (None, CompositeKeyVal::Null) => true,
                (Some(a), CompositeKeyVal::UInt64(b)) => a == *b,
                _ => false,
            })
        }
        DataType::Boolean => match col {
            VortexColumn::ArrowFallback { array, offset, .. } => {
                arrow_col_row_eq_key_val(array.as_ref(), dt, *offset + row, target)
            }
            VortexColumn::Constant { scalar, .. } => {
                let val = scalar.as_bool_opt().and_then(|b| b.value());
                Ok(match (val, target) {
                    (None, CompositeKeyVal::Null) => true,
                    (Some(a), CompositeKeyVal::Bool(b)) => a == *b,
                    _ => false,
                })
            }
            _ => Err(DataFusionError::Execution(
                "unsupported Boolean column representation in FusedUnorderedLimitExec".to_owned(),
            )),
        },
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => {
            resolver.with_str_bytes(col, row, ctx, |opt| match (opt, target) {
                (None, CompositeKeyVal::Null) => true,
                (Some(a), CompositeKeyVal::Str(b)) => a == b.as_bytes(),
                (Some(a), CompositeKeyVal::Bytes(b)) => a == b.as_slice(),
                _ => false,
            })
        }
        other => Err(DataFusionError::Execution(format!(
            "unsupported group key data type in FusedUnorderedLimitExec: {other:?}"
        ))),
    }
}

/// Returns the borrowed byte length of a string/binary value (including
/// dictionary-encoded string/binary columns) at `row` without allocating, so
/// Phase A can pre-admit owned pilot key bytes BEFORE calling
/// [`extract_composite_key_val`].
#[inline]
fn arrow_varlen_byte_len(array: &dyn Array, row: usize) -> usize {
    if array.is_null(row) {
        return 0;
    }
    if let Some(bytes) = read_arrow_bytes(array, row) {
        return bytes.len();
    }
    macro_rules! dict_byte_len {
        ($key_ty:ty) => {
            if let Some(dict) = array
                .as_any()
                .downcast_ref::<arrow::array::DictionaryArray<$key_ty>>()
            {
                let key = dict.keys().value(row);
                return usize::try_from(key)
                    .ok()
                    .and_then(|val_idx| read_arrow_bytes(dict.values().as_ref(), val_idx))
                    .map_or(0, <[u8]>::len);
            }
        };
    }
    if let DataType::Dictionary(key_dt, _) = array.data_type() {
        match key_dt.as_ref() {
            DataType::Int8 => dict_byte_len!(arrow::datatypes::Int8Type),
            DataType::Int16 => dict_byte_len!(arrow::datatypes::Int16Type),
            DataType::Int32 => dict_byte_len!(arrow::datatypes::Int32Type),
            DataType::Int64 => dict_byte_len!(arrow::datatypes::Int64Type),
            DataType::UInt8 => dict_byte_len!(arrow::datatypes::UInt8Type),
            DataType::UInt16 => dict_byte_len!(arrow::datatypes::UInt16Type),
            DataType::UInt32 => dict_byte_len!(arrow::datatypes::UInt32Type),
            DataType::UInt64 => dict_byte_len!(arrow::datatypes::UInt64Type),
            _ => {}
        }
    }
    0
}

/// Checks whether row `row` of `rb` matches any locked group in `locked_keys`
/// by borrowing without allocating.
///
/// # Errors
///
/// Returns [`DataFusionError`] if column comparison fails.
fn find_matching_group_in_rb(
    rb: &RecordBatch,
    row: usize,
    group_scan_cols: &[(usize, DataType)],
    locked_keys: &[Vec<CompositeKeyVal>],
) -> DataFusionResult<Option<usize>> {
    'group: for (slot, key) in locked_keys.iter().enumerate() {
        for (pos, &(scan_col, ref dt)) in group_scan_cols.iter().enumerate() {
            if !arrow_col_row_eq_key_val(rb.column(scan_col).as_ref(), dt, row, &key[pos])? {
                continue 'group;
            }
        }
        return Ok(Some(slot));
    }
    Ok(None)
}

/// Lazily peeled secondary columns for one `StructArray` span, populated ONLY
/// if at least one row in the span hits the primary fixed-key filter.
struct LazySecondarySpan<'a> {
    /// Original leaf array covering `base_off..base_off + base_len`.
    leaf: &'a VortexArrayRef,
    /// Start offset in `leaf`.
    base_off: usize,
    /// Row length of this span.
    base_len: usize,
    /// Lazily peeled `(seg_start, seg_end, DecodedSegment)` covering `0..base_len`.
    segments: Option<Vec<(usize, usize, DecodedSegment)>>,
}

impl<'a> LazySecondarySpan<'a> {
    /// Creates an unpeeled secondary-column handle for one `StructArray` span.
    fn new(leaf: &'a VortexArrayRef, base_off: usize, base_len: usize) -> Self {
        Self {
            leaf,
            base_off,
            base_len,
            segments: None,
        }
    }

    /// Ensures secondary columns are peeled for this span and checks whether
    /// `candidate_groups` match at `span_row` (`0..base_len`), incrementing
    /// `local_counts[g]` on match.
    ///
    /// # Errors
    ///
    /// Returns [`DataFusionError`] if peeling or row reading fails.
    fn verify_and_count(
        &mut self,
        span_row: usize,
        candidate_groups: &[usize],
        matcher: &LockedGroupMatcher,
        local_counts: &mut [i64],
        resolver: &mut SpanProbeDictResolver,
        ctx: &mut ExecutionCtx,
    ) -> DataFusionResult<()> {
        if candidate_groups.is_empty() {
            return Ok(());
        }
        if matcher.secondary_positions.is_empty() {
            let slot = candidate_groups[0];
            local_counts[slot] = local_counts[slot].saturating_add(1);
            return Ok(());
        }
        #[cfg(test)]
        matcher
            .stats
            .secondary_probes
            .fetch_add(1, AtomicOrdering::Relaxed);

        if self.segments.is_none() {
            #[cfg(test)]
            matcher
                .stats
                .secondary_spans_peeled
                .fetch_add(1, AtomicOrdering::Relaxed);
            let sliced = if self.base_off == 0 && self.base_len == self.leaf.len() {
                self.leaf.clone()
            } else {
                self.leaf
                    .slice(self.base_off..self.base_off + self.base_len)
                    .map_err(|e| DataFusionError::External(Box::new(e)))?
            };
            let peeled = peel_scan_batch(
                VortexScanBatch::Vortex(sliced),
                &matcher.secondary_scan_cols,
                ctx,
            )?;
            let mut indexed = Vec::with_capacity(peeled.len());
            let mut offset = 0usize;
            for seg in peeled {
                let end = offset + seg.len;
                indexed.push((offset, end, seg));
                offset = end;
            }
            self.segments = Some(indexed);
        }

        let segs = self
            .segments
            .as_ref()
            .expect("secondary segments initialized above");
        let Some((seg_start, _, seg)) = segs
            .iter()
            .find(|&&(start, end, _)| span_row >= start && span_row < end)
        else {
            return Ok(());
        };
        let local_row = span_row - seg_start;

        'cand: for &g in candidate_groups {
            let key = &matcher.locked_keys[g];
            for (sec_idx, &pos) in matcher.secondary_positions.iter().enumerate() {
                let (_, ref dt) = matcher.group_scan_cols[pos];
                if !vortex_col_row_eq_key_val(
                    &seg.columns[sec_idx],
                    dt,
                    local_row,
                    &key[pos],
                    resolver,
                    ctx,
                )? {
                    continue 'cand;
                }
            }
            local_counts[g] = local_counts[g].saturating_add(1);
            return Ok(());
        }
        Ok(())
    }
}

/// Attempts prepared-tile fixed-key-first consumption for a signed or unsigned
/// integer primary column span, returning `Ok(true)` if consumed via
/// [`PreparedPrimitive`] or `Ok(false)` when fallback is required.
///
/// Pre-admits [`PreparedPrimitive<T>`] auxiliary buffers (RLE child buffers,
/// validity bitmaps, chunk offsets) against `worker_res` BEFORE preparation.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, Vortex decoding failure, or
/// memory-pool exhaustion.
#[expect(
    clippy::too_many_arguments,
    reason = "prepared-tile scanner coordinates filter, lazy secondary span, counters, and reservation"
)]
fn try_consume_primary_tile<T: FastLanesChunkUnpack + PrimaryFilterInt>(
    array: &VortexArrayRef,
    ancestor: &Validity,
    local_start: usize,
    filter: &PrimaryFixedFilter,
    matcher: &LockedGroupMatcher,
    lazy_sec: &mut LazySecondarySpan<'_>,
    local_counts: &mut [i64],
    tile_scratch: &mut PrimitiveTileScratch<T>,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    worker_res: &mut FusedReservation,
    base_bytes: usize,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<bool> {
    let aux_bytes = prepared_primitive_aux_bytes::<T>(array, ancestor);
    worker_res.sync(base_bytes.saturating_add(aux_bytes))?;
    let ancestors = std::slice::from_ref(ancestor);
    let Some(prepared) = PreparedPrimitive::<T>::try_new(array.clone(), ancestors, ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?
    else {
        worker_res.sync(base_bytes)?;
        return Ok(false);
    };

    let len = prepared.len();
    let has_null = filter.has_null();
    let has_secondary = !matcher.secondary_positions.is_empty();
    let mut row = 0_usize;
    let mut matched_local_rows = [0_u16; FL_CHUNK_SIZE];
    while row < len {
        check_cancelled(cancel)?;
        let end = (row + FL_CHUNK_SIZE).min(len);
        let run_tile = || -> DataFusionResult<usize> {
            let tile = prepared
                .decode_tile(row..end, tile_scratch)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            #[cfg(test)]
            matcher
                .stats
                .prepared_tiles
                .fetch_add(1, AtomicOrdering::Relaxed);

            let mut matched_len = 0_usize;
            match tile.validity {
                TileValidity::AllNull => {
                    if has_null {
                        let cands = filter.null_groups();
                        if !has_secondary {
                            if let Some(&slot) = cands.first() {
                                local_counts[slot] = local_counts[slot].saturating_add(
                                    i64::try_from(tile.values.len()).unwrap_or(i64::MAX),
                                );
                            }
                        } else if !cands.is_empty() {
                            for local_r in 0..tile.values.len() {
                                matched_local_rows[matched_len] =
                                    u16::try_from(local_r).unwrap_or(u16::MAX);
                                matched_len += 1;
                            }
                        }
                    } else {
                        #[cfg(test)]
                        matcher
                            .stats
                            .rows_rejected_on_fixed_key
                            .fetch_add(tile.values.len(), AtomicOrdering::Relaxed);
                    }
                }
                TileValidity::AllValid => {
                    #[cfg(test)]
                    let mut rejected = 0usize;
                    for (local_r, &raw_v) in tile.values.iter().enumerate() {
                        if raw_v.matches_filter(filter) {
                            let cands = raw_v.filter_groups(filter);
                            if !has_secondary {
                                if let Some(&slot) = cands.first() {
                                    local_counts[slot] = local_counts[slot].saturating_add(1);
                                }
                            } else if !cands.is_empty() {
                                matched_local_rows[matched_len] =
                                    u16::try_from(local_r).unwrap_or(u16::MAX);
                                matched_len += 1;
                            }
                        } else {
                            #[cfg(test)]
                            {
                                rejected += 1;
                            }
                        }
                    }
                    #[cfg(test)]
                    matcher
                        .stats
                        .rows_rejected_on_fixed_key
                        .fetch_add(rejected, AtomicOrdering::Relaxed);
                }
                TileValidity::Mask(mask) => {
                    #[cfg(test)]
                    let mut rejected = 0usize;
                    for (local_r, (&raw_v, &is_valid)) in
                        tile.values.iter().zip(mask.iter()).enumerate()
                    {
                        if is_valid {
                            if raw_v.matches_filter(filter) {
                                let cands = raw_v.filter_groups(filter);
                                if !has_secondary {
                                    if let Some(&slot) = cands.first() {
                                        local_counts[slot] = local_counts[slot].saturating_add(1);
                                    }
                                } else if !cands.is_empty() {
                                    matched_local_rows[matched_len] =
                                        u16::try_from(local_r).unwrap_or(u16::MAX);
                                    matched_len += 1;
                                }
                            } else {
                                #[cfg(test)]
                                {
                                    rejected += 1;
                                }
                            }
                        } else if has_null {
                            let cands = filter.null_groups();
                            if !has_secondary {
                                if let Some(&slot) = cands.first() {
                                    local_counts[slot] = local_counts[slot].saturating_add(1);
                                }
                            } else if !cands.is_empty() {
                                matched_local_rows[matched_len] =
                                    u16::try_from(local_r).unwrap_or(u16::MAX);
                                matched_len += 1;
                            }
                        } else {
                            #[cfg(test)]
                            {
                                rejected += 1;
                            }
                        }
                    }
                    #[cfg(test)]
                    matcher
                        .stats
                        .rows_rejected_on_fixed_key
                        .fetch_add(rejected, AtomicOrdering::Relaxed);
                }
            }
            Ok(matched_len)
        };
        #[cfg(test)]
        let matched_len = super::test_support::run_in_worker_hot_loop_scope(run_tile)?;
        #[cfg(not(test))]
        let matched_len = {
            let mut run_tile = run_tile;
            run_tile()?
        };

        if matched_len > 0 {
            let tile = prepared
                .decode_tile(row..end, tile_scratch)
                .map_err(|e| DataFusionError::External(Box::new(e)))?;
            for &local_r_u16 in &matched_local_rows[..matched_len] {
                let local_r = usize::from(local_r_u16);
                let is_valid = match tile.validity {
                    TileValidity::AllNull => false,
                    TileValidity::AllValid => true,
                    TileValidity::Mask(mask) => mask[local_r],
                };
                let cands = if is_valid {
                    tile.values[local_r].filter_groups(filter)
                } else {
                    filter.null_groups()
                };
                lazy_sec.verify_and_count(
                    local_start + row + local_r,
                    cands,
                    matcher,
                    local_counts,
                    resolver,
                    ctx,
                )?;
            }
        }
        row = end;
    }
    drop(prepared);
    worker_res.sync(base_bytes)?;
    Ok(true)
}

/// Processes one `VortexScanBatch` in Phase B using fixed-key-first prepared
/// tiles when available, or borrowed zero-allocation probing on fallback.
///
/// Retires span-scoped decoded dictionaries after every span/segment completes.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, Vortex decoding, memory-pool
/// exhaustion, or Arrow fallback failure.
#[expect(
    clippy::too_many_arguments,
    reason = "Phase B batch consumer coordinates matcher, scratch, probe resolver, and reservation"
)]
fn consume_phase_b_batch(
    batch: VortexScanBatch,
    raw_schema: &SchemaRef,
    matcher: &LockedGroupMatcher,
    local_counts: &mut [i64],
    tile_scratch: &mut PrimaryTileScratch,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    worker_res: &mut FusedReservation,
    base_bytes: usize,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    check_cancelled(cancel)?;
    match (&matcher.primary_fixed, batch) {
        (Some(filter), VortexScanBatch::Vortex(chunk)) => {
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
                check_cancelled(cancel)?;
                let struct_arr = leaf
                    .clone()
                    .execute::<StructArray>(ctx)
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
                    struct_arr.unmasked_field(filter.scan_col()),
                    base_off,
                    base_len,
                    0,
                    &mut col_spans,
                );

                let mut lazy_sec = LazySecondarySpan::new(&leaf, base_off, base_len);

                let span_res: DataFusionResult<()> = (|| {
                    for &(ref col_leaf, span_off, span_len, local_start) in &col_spans {
                        if span_len == 0 {
                            continue;
                        }
                        check_cancelled(cancel)?;
                        let span_ancestor = if local_start == 0 && span_len == base_len {
                            base_ancestor.clone()
                        } else {
                            slice_validity(&base_ancestor, local_start, span_len)?
                        };
                        let sliced_col = if span_off == 0 && span_len == col_leaf.len() {
                            col_leaf.clone()
                        } else {
                            col_leaf
                                .slice(span_off..span_off + span_len)
                                .map_err(|e| DataFusionError::External(Box::new(e)))?
                        };
                        let unwrapped = unwrap_prim_extension(unwrap_shared(sliced_col));
                        let consumed = match tile_scratch {
                            PrimaryTileScratch::I8(ts) => try_consume_primary_tile::<i8>(
                                &unwrapped,
                                &span_ancestor,
                                local_start,
                                filter,
                                matcher,
                                &mut lazy_sec,
                                local_counts,
                                ts,
                                resolver,
                                ctx,
                                worker_res,
                                base_bytes,
                                cancel,
                            )?,
                            PrimaryTileScratch::I16(ts) => try_consume_primary_tile::<i16>(
                                &unwrapped,
                                &span_ancestor,
                                local_start,
                                filter,
                                matcher,
                                &mut lazy_sec,
                                local_counts,
                                ts,
                                resolver,
                                ctx,
                                worker_res,
                                base_bytes,
                                cancel,
                            )?,
                            PrimaryTileScratch::I32(ts) => try_consume_primary_tile::<i32>(
                                &unwrapped,
                                &span_ancestor,
                                local_start,
                                filter,
                                matcher,
                                &mut lazy_sec,
                                local_counts,
                                ts,
                                resolver,
                                ctx,
                                worker_res,
                                base_bytes,
                                cancel,
                            )?,
                            PrimaryTileScratch::I64(ts) => try_consume_primary_tile::<i64>(
                                &unwrapped,
                                &span_ancestor,
                                local_start,
                                filter,
                                matcher,
                                &mut lazy_sec,
                                local_counts,
                                ts,
                                resolver,
                                ctx,
                                worker_res,
                                base_bytes,
                                cancel,
                            )?,
                            PrimaryTileScratch::U8(ts) => try_consume_primary_tile::<u8>(
                                &unwrapped,
                                &span_ancestor,
                                local_start,
                                filter,
                                matcher,
                                &mut lazy_sec,
                                local_counts,
                                ts,
                                resolver,
                                ctx,
                                worker_res,
                                base_bytes,
                                cancel,
                            )?,
                            PrimaryTileScratch::U16(ts) => try_consume_primary_tile::<u16>(
                                &unwrapped,
                                &span_ancestor,
                                local_start,
                                filter,
                                matcher,
                                &mut lazy_sec,
                                local_counts,
                                ts,
                                resolver,
                                ctx,
                                worker_res,
                                base_bytes,
                                cancel,
                            )?,
                            PrimaryTileScratch::U32(ts) => try_consume_primary_tile::<u32>(
                                &unwrapped,
                                &span_ancestor,
                                local_start,
                                filter,
                                matcher,
                                &mut lazy_sec,
                                local_counts,
                                ts,
                                resolver,
                                ctx,
                                worker_res,
                                base_bytes,
                                cancel,
                            )?,
                            PrimaryTileScratch::U64(ts) => try_consume_primary_tile::<u64>(
                                &unwrapped,
                                &span_ancestor,
                                local_start,
                                filter,
                                matcher,
                                &mut lazy_sec,
                                local_counts,
                                ts,
                                resolver,
                                ctx,
                                worker_res,
                                base_bytes,
                                cancel,
                            )?,
                            PrimaryTileScratch::None => false,
                        };
                        if !consumed {
                            // Fallback for this single sub-span only (never double-counting
                            // already-consumed sub-spans).
                            let sub_leaf = if base_off + local_start == 0 && span_len == leaf.len()
                            {
                                leaf.clone()
                            } else {
                                leaf.slice(
                                    base_off + local_start..base_off + local_start + span_len,
                                )
                                .map_err(|e| DataFusionError::External(Box::new(e)))?
                            };
                            if let Some((rb, _batch_bytes)) = admit_and_decode_scan_batch(
                                VortexScanBatch::Vortex(sub_leaf),
                                raw_schema,
                                ctx,
                                worker_res,
                                base_bytes,
                            )? {
                                consume_arrow_batch_fixed_first(
                                    &rb,
                                    filter,
                                    matcher,
                                    local_counts,
                                    cancel,
                                )?;
                                drop(rb);
                                worker_res.sync_exact(base_bytes)?;
                            }
                        }
                    }
                    Ok(())
                })();
                resolver.retire_span();
                span_res?;
            }
            Ok(())
        }
        (Some(filter), VortexScanBatch::Arrow(rb)) => {
            let batch_bytes = rb.get_array_memory_size();
            worker_res.sync_exact(base_bytes.saturating_add(batch_bytes))?;
            consume_arrow_batch_fixed_first(&rb, filter, matcher, local_counts, cancel)?;
            drop(rb);
            worker_res.sync_exact(base_bytes)?;
            Ok(())
        }
        (None, scan_batch) => {
            let needed_cols: Vec<usize> = matcher
                .group_scan_cols
                .iter()
                .map(|&(scan_col, _)| scan_col)
                .collect();
            let segs = peel_scan_batch(scan_batch, &needed_cols, ctx)?;
            for seg in &segs {
                let seg_res: DataFusionResult<()> = (|| {
                    for row in 0..seg.len {
                        if (row & CANCEL_POLL_ROW_MASK) == 0 {
                            check_cancelled(cancel)?;
                        }
                        'group: for (slot, key) in matcher.locked_keys.iter().enumerate() {
                            for (pos, (_, dt)) in matcher.group_scan_cols.iter().enumerate() {
                                if !vortex_col_row_eq_key_val(
                                    &seg.columns[pos],
                                    dt,
                                    row,
                                    &key[pos],
                                    resolver,
                                    ctx,
                                )? {
                                    continue 'group;
                                }
                            }
                            local_counts[slot] = local_counts[slot].saturating_add(1);
                            break;
                        }
                    }
                    Ok(())
                })();
                resolver.retire_span();
                seg_res?;
            }
            Ok(())
        }
    }
}

/// Consumes an Arrow [`RecordBatch`] in Phase B using fixed-key-first
/// rejection before borrowing secondary columns.
///
/// # Errors
///
/// Returns [`DataFusionError`] if cancellation triggers or column decoding /
/// comparison fails.
fn consume_arrow_batch_fixed_first(
    rb: &RecordBatch,
    filter: &PrimaryFixedFilter,
    matcher: &LockedGroupMatcher,
    local_counts: &mut [i64],
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let prim_col = rb.column(filter.scan_col()).as_ref();
    let has_null = filter.has_null();
    let single_col = matcher.secondary_positions.is_empty();

    let mut run_rows = || -> DataFusionResult<()> {
        for row in 0..rb.num_rows() {
            if (row & CANCEL_POLL_ROW_MASK) == 0 {
                check_cancelled(cancel)?;
            }
            let cands: &[usize] = if prim_col.is_null(row) {
                if !has_null {
                    continue;
                }
                filter.null_groups()
            } else {
                match filter {
                    PrimaryFixedFilter::Signed { dt, .. } => {
                        let v = read_arrow_i64(prim_col, dt, row)?;
                        if !filter.contains_i64(v) {
                            continue;
                        }
                        filter.groups_for_i64(v)
                    }
                    PrimaryFixedFilter::Unsigned { dt, .. } => {
                        let v = read_arrow_u64(prim_col, dt, row)?;
                        if !filter.contains_u64(v) {
                            continue;
                        }
                        filter.groups_for_u64(v)
                    }
                }
            };
            if cands.is_empty() {
                continue;
            }
            if single_col {
                let slot = cands[0];
                local_counts[slot] = local_counts[slot].saturating_add(1);
                continue;
            }
            #[cfg(test)]
            matcher
                .stats
                .secondary_probes
                .fetch_add(1, AtomicOrdering::Relaxed);
            'cand: for &g in cands {
                let key = &matcher.locked_keys[g];
                for &pos in &matcher.secondary_positions {
                    let (scan_col, ref dt) = matcher.group_scan_cols[pos];
                    if !arrow_col_row_eq_key_val(rb.column(scan_col).as_ref(), dt, row, &key[pos])?
                    {
                        continue 'cand;
                    }
                }
                local_counts[g] = local_counts[g].saturating_add(1);
                break;
            }
        }
        Ok(())
    };
    #[cfg(test)]
    if rb.num_rows() > 0 {
        return super::test_support::run_in_worker_hot_loop_scope(run_rows);
    }
    run_rows()
}

/// Drains every batch from `stream` into `local_counts` while honoring
/// `attempt_cancel` and tracking worker scratch against `worker_res`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, scan/decode failure, or memory
/// pool exhaustion.
#[expect(
    clippy::too_many_arguments,
    reason = "stream drainer coordinates stream, matcher, counters, resolver, reservation, and cancel"
)]
async fn drain_phase_b_stream(
    stream: &mut BoxStream<'static, DataFusionResult<VortexScanBatch>>,
    raw_schema: &SchemaRef,
    matcher: &LockedGroupMatcher,
    local_counts: &mut [i64],
    tile_scratch: &mut PrimaryTileScratch,
    resolver: &mut SpanProbeDictResolver,
    ctx: &mut ExecutionCtx,
    worker_res: &mut FusedReservation,
    base_bytes: usize,
    attempt_cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    loop {
        let next_item = match attempt_cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                item = stream.next() => item,
            },
            None => stream.next().await,
        };
        let Some(item) = next_item else {
            break;
        };
        let batch = item?;
        #[cfg(test)]
        let _active_guard = ActiveWorkerGuard::enter(&matcher.stats);
        #[cfg(test)]
        matcher.stats.phase_b_rows_received.fetch_add(
            match &batch {
                VortexScanBatch::Vortex(arr) => arr.len(),
                VortexScanBatch::Arrow(rb) => rb.num_rows(),
            },
            AtomicOrdering::Relaxed,
        );
        consume_phase_b_batch(
            batch,
            raw_schema,
            matcher,
            local_counts,
            tile_scratch,
            resolver,
            ctx,
            worker_res,
            base_bytes,
            attempt_cancel,
        )?;
        worker_res.sync(base_bytes)?;
    }
    Ok(())
}

/// Converts a locked signed integer/temporal value `v` to a DataFusion
/// [`ScalarValue`] matching `dt`, returning `None` for unsupported types or
/// out-of-range casts.
fn signed_key_to_scalar(dt: &DataType, v: i64) -> Option<ScalarValue> {
    match dt {
        DataType::Int8 => Some(ScalarValue::Int8(Some(i8::try_from(v).ok()?))),
        DataType::Int16 => Some(ScalarValue::Int16(Some(i16::try_from(v).ok()?))),
        DataType::Int32 => Some(ScalarValue::Int32(Some(i32::try_from(v).ok()?))),
        DataType::Int64 => Some(ScalarValue::Int64(Some(v))),
        DataType::Date32 => Some(ScalarValue::Date32(Some(i32::try_from(v).ok()?))),
        DataType::Date64 => Some(ScalarValue::Date64(Some(v))),
        DataType::Timestamp(TimeUnit::Second, tz) => {
            Some(ScalarValue::TimestampSecond(Some(v), tz.clone()))
        }
        DataType::Timestamp(TimeUnit::Millisecond, tz) => {
            Some(ScalarValue::TimestampMillisecond(Some(v), tz.clone()))
        }
        DataType::Timestamp(TimeUnit::Microsecond, tz) => {
            Some(ScalarValue::TimestampMicrosecond(Some(v), tz.clone()))
        }
        DataType::Timestamp(TimeUnit::Nanosecond, tz) => {
            Some(ScalarValue::TimestampNanosecond(Some(v), tz.clone()))
        }
        _ => None,
    }
}

/// Converts a locked unsigned integer value `v` to a DataFusion [`ScalarValue`]
/// matching `dt`, returning `None` for unsupported types or out-of-range casts.
fn unsigned_key_to_scalar(dt: &DataType, v: u64) -> Option<ScalarValue> {
    match dt {
        DataType::UInt8 => Some(ScalarValue::UInt8(Some(u8::try_from(v).ok()?))),
        DataType::UInt16 => Some(ScalarValue::UInt16(Some(u16::try_from(v).ok()?))),
        DataType::UInt32 => Some(ScalarValue::UInt32(Some(u32::try_from(v).ok()?))),
        DataType::UInt64 => Some(ScalarValue::UInt64(Some(v))),
        _ => None,
    }
}

/// Builds a Phase B `(VortexSource, FileScanConfig)` with a pushed-down
/// primary-key `IN (locked_keys)` (and `OR primary_col IS NULL` whenever a
/// locked candidate has a `NULL` primary key) predicate conjuncted onto any
/// existing scan predicate.
///
/// Returns `None` when the locked primary-key count exceeds
/// [`PHASE_B_PUSHDOWN_MAX_KEYS`], the type is unsupported, or [`VortexSource`]
/// declines pushdown, allowing callers to fall back cleanly to the original
/// scan config while retaining the exact downstream matcher.
fn build_phase_b_primary_pushdown(
    spec: &FusedUnorderedLimitSpec,
    filter: &PrimaryFixedFilter,
    worker_cancel: &CancellationToken,
    pool: &Arc<dyn MemoryPool>,
) -> Option<(Arc<VortexSource>, FileScanConfig)> {
    let (scan_col, literals, has_nulls) = match filter {
        PrimaryFixedFilter::Signed {
            scan_col,
            dt,
            values,
            null_groups,
            ..
        } => {
            if values.len() > PHASE_B_PUSHDOWN_MAX_KEYS {
                return None;
            }
            let mut lits: Vec<Arc<dyn PhysicalExpr>> = Vec::with_capacity(values.len());
            for &v in values {
                let sv = signed_key_to_scalar(dt, v)?;
                lits.push(Arc::new(Literal::new(sv)));
            }
            (*scan_col, lits, !null_groups.is_empty())
        }
        PrimaryFixedFilter::Unsigned {
            scan_col,
            dt,
            values,
            null_groups,
            ..
        } => {
            if values.len() > PHASE_B_PUSHDOWN_MAX_KEYS {
                return None;
            }
            let mut lits: Vec<Arc<dyn PhysicalExpr>> = Vec::with_capacity(values.len());
            for &v in values {
                let sv = unsigned_key_to_scalar(dt, v)?;
                lits.push(Arc::new(Literal::new(sv)));
            }
            (*scan_col, lits, !null_groups.is_empty())
        }
    };

    if literals.is_empty() && !has_nulls {
        return None;
    }

    let field = spec.raw_schema.fields().get(scan_col)?;
    let col_expr: Arc<dyn PhysicalExpr> = Arc::new(Column::new(field.name(), scan_col));
    let non_null_expr: Option<Arc<dyn PhysicalExpr>> = if literals.is_empty() {
        None
    } else if literals.len() == 1 {
        let single = literals.into_iter().next().expect("checked len == 1");
        Some(Arc::new(BinaryExpr::new(
            Arc::clone(&col_expr),
            Operator::Eq,
            single,
        )))
    } else {
        Some(in_list(Arc::clone(&col_expr), literals, &false, &spec.raw_schema).ok()?)
    };

    let pred: Arc<dyn PhysicalExpr> = match (non_null_expr, has_nulls) {
        (Some(expr), false) => expr,
        (None, true) => Arc::new(IsNullExpr::new(col_expr)),
        (Some(expr), true) => Arc::new(BinaryExpr::new(
            expr,
            Operator::Or,
            Arc::new(IsNullExpr::new(col_expr)),
        )),
        (None, false) => return None,
    };

    let prop = spec
        .file_scan_config
        .try_pushdown_filters(vec![pred], &ConfigOptions::default())
        .ok()?;
    if !prop.filters.iter().all(|p| matches!(p, PushedDown::Yes)) {
        return None;
    }
    let updated_fsc = prop.updated_node?.downcast_ref::<FileScanConfig>()?.clone();
    let updated_vs = Arc::new(
        updated_fsc
            .file_source()
            .downcast_ref::<VortexSource>()?
            .clone(),
    );
    crate::oracle::vortex_scan::bind_source_attempt_context(
        &updated_vs,
        Some(worker_cancel.clone()),
        Some(Arc::clone(pool)),
    );
    Some((updated_vs, updated_fsc))
}

/// Runs one Phase B parallel worker draining its seeded `initial_stream` /
/// `initial_morsel` followed by stealable morsels from `scheduler`.
///
/// Pre-admits counter and tile-scratch backing against [`FusedReservation`]
/// BEFORE allocating.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, scan/decode error, or memory
/// pool exhaustion.
#[expect(
    clippy::too_many_arguments,
    reason = "spawned worker owns its independent handles, scheduler, matcher, and reservation"
)]
async fn run_phase_b_worker(
    worker_idx: usize,
    mut initial_stream: Option<BoxStream<'static, DataFusionResult<VortexScanBatch>>>,
    mut initial_morsel: Option<Morsel>,
    scheduler: Arc<MorselScheduler>,
    spec: Arc<FusedUnorderedLimitSpec>,
    phase_b_source: Arc<VortexSource>,
    phase_b_config: Arc<FileScanConfig>,
    matcher: Arc<LockedGroupMatcher>,
    object_store: Arc<dyn ObjectStore>,
    shared_dicts: Arc<SharedProbeDictCache>,
    pool: Arc<dyn MemoryPool>,
    attempt_cancel: Option<CancellationToken>,
) -> DataFusionResult<(Vec<i64>, FusedReservation)> {
    let mut worker_res = FusedReservation::new("FusedUnorderedLimitExec[worker]", &pool);
    let base_bytes = matcher
        .num_groups()
        .saturating_mul(size_of::<i64>())
        .saturating_add(PrimaryTileScratch::required_bytes_for_filter(
            matcher.primary_fixed.as_ref(),
        ));
    // Admit worker counters and tile scratch BEFORE allocating.
    worker_res.sync(base_bytes)?;
    let mut local_counts = vec![0_i64; matcher.num_groups()];
    let mut tile_scratch = PrimaryTileScratch::for_filter(matcher.primary_fixed.as_ref());

    let vx_session = phase_b_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();
    let mut resolver = SpanProbeDictResolver::new(
        shared_dicts,
        &pool,
        "FusedUnorderedLimitExec[prim_dict_probe]",
    );

    // 1. Drain any remaining batches from the pilot morsel (worker 0 only).
    if let Some(mut stream) = initial_stream.take() {
        drain_phase_b_stream(
            &mut stream,
            &spec.raw_schema,
            &matcher,
            &mut local_counts,
            &mut tile_scratch,
            &mut resolver,
            &mut ctx,
            &mut worker_res,
            base_bytes,
            attempt_cancel.as_ref(),
        )
        .await?;
    }

    // 2. Process the seeded initial morsel, then steal remaining morsels.
    while let Some(morsel) = initial_morsel
        .take()
        .or_else(|| scheduler.next_for_worker(worker_idx))
    {
        check_cancelled(attempt_cancel.as_ref())?;
        let open_fut = phase_b_source.open_scan_batches(
            Arc::clone(&object_store),
            phase_b_config.as_ref(),
            morsel.group_idx,
            morsel.file,
        )?;
        let mut batch_stream = match &attempt_cancel {
            Some(token) => tokio::select! {
                biased;
                () = token.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                res = open_fut => res?,
            },
            None => open_fut.await?,
        };
        drain_phase_b_stream(
            &mut batch_stream,
            &spec.raw_schema,
            &matcher,
            &mut local_counts,
            &mut tile_scratch,
            &mut resolver,
            &mut ctx,
            &mut worker_res,
            base_bytes,
            attempt_cancel.as_ref(),
        )
        .await?;
    }

    resolver.retire_span();
    Ok((local_counts, worker_res))
}

/// Computes conservative fixed container backing bytes for a `HashMap` of
/// `cap` capacity with key `K` and value `V` (accounting for hashbrown's 7/8
/// load factor and control bytes).
#[inline]
fn hash_map_backing_bytes<K, V>(cap: usize) -> usize {
    let buckets = cap
        .max(1)
        .saturating_mul(8)
        .div_ceil(7)
        .next_power_of_two()
        .max(8);
    buckets.saturating_mul(
        size_of::<K>()
            .saturating_add(size_of::<V>())
            .saturating_add(1),
    )
}

/// Computes total owned heap bytes for one composite group key `key`.
#[inline]
fn composite_key_owned_bytes(key: &[CompositeKeyVal], cap: usize) -> usize {
    cap.saturating_mul(size_of::<CompositeKeyVal>())
        .saturating_add(key.iter().map(CompositeKeyVal::heap_bytes).sum())
}

/// Estimates a decoded Arrow buffer byte upper bound for one Vortex column
/// array `arr` targeting `field`, BEFORE `execute_arrow` allocates buffers,
/// delegating to the single-owner decoded-size estimator in
/// [`super::distinct_exec::estimate_vortex_decoded_array_bytes`].
fn estimate_vortex_col_decoded_bytes(
    arr: &VortexArrayRef,
    field: &arrow::datatypes::Field,
) -> usize {
    let row_count = arr.len();
    if row_count == 0 {
        return 0;
    }
    super::distinct_exec::estimate_vortex_decoded_array_bytes(arr, field.data_type(), row_count)
}

/// Estimates decoded Arrow buffer bytes for a single column `field` over
/// `row_count` rows given its encoded byte footprint `encoded_bytes`.
fn estimate_field_decoded_bytes(
    field: &arrow::datatypes::Field,
    row_count: usize,
    encoded_bytes: usize,
) -> usize {
    let validity_bytes = if field.is_nullable() {
        row_count.div_ceil(8)
    } else {
        0
    };
    let payload_and_overhead = match field.data_type() {
        DataType::Utf8 | DataType::Binary => row_count
            .saturating_add(1)
            .saturating_mul(size_of::<i32>())
            .saturating_add(encoded_bytes.saturating_mul(8)),
        DataType::LargeUtf8 | DataType::LargeBinary => row_count
            .saturating_add(1)
            .saturating_mul(size_of::<i64>())
            .saturating_add(encoded_bytes.saturating_mul(8)),
        DataType::Utf8View | DataType::BinaryView => row_count
            .saturating_mul(16)
            .saturating_add(encoded_bytes.saturating_mul(8)),
        DataType::Boolean => row_count.div_ceil(8),
        DataType::FixedSizeBinary(w) => row_count.saturating_mul(usize::try_from(*w).unwrap_or(0)),
        other => {
            if let Some(width) = other.primitive_width() {
                row_count.saturating_mul(width)
            } else {
                row_count
                    .saturating_mul(size_of::<i64>())
                    .saturating_add(encoded_bytes.saturating_mul(8))
            }
        }
    };
    payload_and_overhead
        .saturating_add(validity_bytes)
        .max(encoded_bytes)
}

/// Estimates a decoded Arrow [`RecordBatch`] byte upper bound for `batch`
/// matching `raw_schema` BEFORE `execute_arrow` allocates Arrow buffers.
fn estimate_scan_batch_decoded_bytes(batch: &VortexScanBatch, raw_schema: &SchemaRef) -> usize {
    match batch {
        VortexScanBatch::Arrow(rb) => rb.get_array_memory_size(),
        VortexScanBatch::Vortex(arr) => {
            if arr.is_empty() {
                return 0;
            }
            let unwrapped = unwrap_shared(arr.clone());
            if let Some(chunked) = unwrapped.as_opt::<Chunked>() {
                return chunked.chunks().iter().fold(0_usize, |acc, chunk| {
                    acc.saturating_add(estimate_scan_batch_decoded_bytes(
                        &VortexScanBatch::Vortex(chunk.clone()),
                        raw_schema,
                    ))
                });
            }
            if let Some(struct_arr) = unwrapped.as_opt::<Struct>() {
                let mut total = 0_usize;
                let nfields = struct_arr.struct_fields().nfields();
                for (col_idx, field) in raw_schema.fields().iter().enumerate() {
                    if col_idx < nfields {
                        total = total.saturating_add(estimate_vortex_col_decoded_bytes(
                            struct_arr.unmasked_field(col_idx),
                            field,
                        ));
                    } else {
                        total = total.saturating_add(estimate_field_decoded_bytes(
                            field,
                            unwrapped.len(),
                            0,
                        ));
                    }
                }
                return total.max(usize::try_from(unwrapped.nbytes()).unwrap_or(usize::MAX));
            }
            let row_count = unwrapped.len();
            let encoded_bytes = usize::try_from(unwrapped.nbytes()).unwrap_or(usize::MAX);
            let mut fixed_and_overhead = 0_usize;
            let mut has_varlen = false;
            for field in raw_schema.fields() {
                if matches!(
                    field.data_type(),
                    DataType::Utf8
                        | DataType::LargeUtf8
                        | DataType::Utf8View
                        | DataType::Binary
                        | DataType::LargeBinary
                        | DataType::BinaryView
                ) {
                    has_varlen = true;
                    fixed_and_overhead = fixed_and_overhead
                        .saturating_add(estimate_field_decoded_bytes(field, row_count, 0));
                } else {
                    fixed_and_overhead = fixed_and_overhead
                        .saturating_add(estimate_field_decoded_bytes(field, row_count, 0));
                }
            }
            let varlen_bound = if has_varlen {
                encoded_bytes.saturating_mul(8)
            } else {
                0
            };
            fixed_and_overhead
                .saturating_add(varlen_bound)
                .max(encoded_bytes)
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Thread-local counter incremented right before `admit_and_decode_scan_batch`
    /// invokes `scan_batch_to_record_batch` (`execute_arrow`) on a non-empty
    /// `VortexScanBatch::Vortex` batch.
    static EXECUTE_ARROW_ENTRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Resets the test-only `execute_arrow` entry counter on the current thread.
#[cfg(test)]
fn reset_execute_arrow_entries() {
    EXECUTE_ARROW_ENTRIES.with(|c| c.set(0));
}

/// Returns the test-only `execute_arrow` entry count on the current thread.
#[cfg(test)]
fn execute_arrow_entries() -> usize {
    EXECUTE_ARROW_ENTRIES.with(std::cell::Cell::get)
}

/// Pre-admits a decoded-size upper bound for `batch` against `reservation`
/// BEFORE `execute_arrow` allocates Arrow buffers, decodes `batch` into a
/// [`RecordBatch`], and reconciles `reservation` to `base_bytes + exact_batch_bytes`
/// so the live Arrow batch stays continuously governed while in use.
///
/// # Errors
///
/// Returns [`DataFusionError::ResourcesExhausted`] BEFORE calling
/// `execute_arrow` if `base_bytes + decoded_bound` exceeds the memory pool, or
/// a [`DataFusionError`] if Vortex Arrow execution fails.
fn admit_and_decode_scan_batch(
    batch: VortexScanBatch,
    raw_schema: &SchemaRef,
    ctx: &mut ExecutionCtx,
    reservation: &mut FusedReservation,
    base_bytes: usize,
) -> DataFusionResult<Option<(RecordBatch, usize)>> {
    let est_batch_bytes = estimate_scan_batch_decoded_bytes(&batch, raw_schema);
    if est_batch_bytes > 0 {
        reservation.sync(base_bytes.saturating_add(est_batch_bytes))?;
    }
    #[cfg(test)]
    if matches!(&batch, VortexScanBatch::Vortex(arr) if !arr.is_empty()) {
        EXECUTE_ARROW_ENTRIES.with(|c| c.set(c.get().saturating_add(1)));
    }
    let Some(rb) = scan_batch_to_record_batch(batch, raw_schema, ctx)? else {
        reservation.sync(base_bytes)?;
        return Ok(None);
    };
    let actual_batch_bytes = rb.get_array_memory_size();
    reservation.sync_exact(base_bytes.saturating_add(actual_batch_bytes))?;
    Ok(Some((rb, actual_batch_bytes)))
}

/// Consumes one decoded Arrow [`RecordBatch`] into a parallel-escape worker's
/// local group-count map while keeping `batch_bytes` continuously charged
/// against `worker_res` for the lifetime of `rb`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, column extraction error, or
/// memory-pool exhaustion.
fn consume_escape_batch(
    rb: &RecordBatch,
    batch_bytes: usize,
    group_scan_cols: &[(usize, DataType)],
    local_map: &mut HashMap<Vec<CompositeKeyVal>, i64>,
    map_key_heap_bytes: &mut usize,
    worker_res: &mut FusedReservation,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    let row_fixed_key_bytes = group_scan_cols
        .len()
        .saturating_mul(size_of::<CompositeKeyVal>());
    for row in 0..rb.num_rows() {
        if (row & CANCEL_POLL_ROW_MASK) == 0 {
            check_cancelled(cancel)?;
        }
        let row_varlen_bytes: usize = group_scan_cols
            .iter()
            .map(|&(scan_col, _)| arrow_varlen_byte_len(rb.column(scan_col).as_ref(), row))
            .sum();
        let live_map_bytes =
            hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(local_map.capacity())
                .saturating_add(*map_key_heap_bytes);
        worker_res.sync(
            live_map_bytes
                .saturating_add(batch_bytes)
                .saturating_add(row_fixed_key_bytes)
                .saturating_add(row_varlen_bytes),
        )?;
        let mut key = Vec::with_capacity(group_scan_cols.len());
        for &(scan_col, _) in group_scan_cols {
            key.push(extract_composite_key_val(
                rb.column(scan_col).as_ref(),
                row,
            )?);
        }
        if let Some(cnt) = local_map.get_mut(&key) {
            *cnt = cnt.saturating_add(1);
        } else {
            let extra = composite_key_owned_bytes(&key, key.capacity());
            let next_key_bytes = map_key_heap_bytes.saturating_add(extra);
            let projected_cap = if local_map.len() >= local_map.capacity() {
                local_map.capacity().saturating_mul(2).max(16)
            } else {
                local_map.capacity()
            };
            let projected_bytes =
                hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(projected_cap)
                    .saturating_add(next_key_bytes)
                    .saturating_add(batch_bytes);
            worker_res.sync(projected_bytes)?;
            *map_key_heap_bytes = next_key_bytes;
            local_map.insert(key, 1);
        }
    }
    Ok(())
}

/// Runs one parallel-escape grouping worker when Phase A exhausts its bounded
/// pilot budget without locking `K` distinct groups.
///
/// Drains its seeded `initial_stream` / `initial_morsel` plus stealable morsels
/// from `scheduler` in parallel, counting every row exactly once into its local
/// group map under `FusedReservation`.
///
/// # Errors
///
/// Returns [`DataFusionError`] on cancellation, scan/decode failure, or memory
/// pool exhaustion.
#[expect(
    clippy::too_many_arguments,
    reason = "parallel-escape worker owns its stream, scheduler, spec, store, pool, and cancel handles"
)]
async fn run_parallel_escape_worker(
    worker_idx: usize,
    mut initial_stream: Option<VortexBatchStream>,
    mut initial_morsel: Option<Morsel>,
    scheduler: Arc<MorselScheduler>,
    spec: Arc<FusedUnorderedLimitSpec>,
    object_store: Arc<dyn ObjectStore>,
    pool: Arc<dyn MemoryPool>,
    attempt_cancel: Option<CancellationToken>,
    #[cfg(test)] stats: Arc<PhaseBStats>,
) -> DataFusionResult<(HashMap<Vec<CompositeKeyVal>, i64>, usize, FusedReservation)> {
    let mut worker_res = FusedReservation::new("FusedUnorderedLimitExec[escape_worker]", &pool);
    let init_cap = spec.limit.min(256);
    worker_res.sync_exact(hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(
        init_cap,
    ))?;
    let mut local_map: HashMap<Vec<CompositeKeyVal>, i64> = HashMap::with_capacity(init_cap);
    let mut map_key_heap_bytes = 0usize;

    let vx_session = spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    if let Some(mut stream) = initial_stream.take() {
        loop {
            let next_item = match &attempt_cancel {
                Some(token) => tokio::select! {
                    biased;
                    () = token.cancelled() => {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    item = stream.next() => item,
                },
                None => stream.next().await,
            };
            let Some(item) = next_item else {
                break;
            };
            let scan_batch = item?;
            #[cfg(test)]
            let _active_guard = ActiveWorkerGuard::enter(&stats);
            let live_map_bytes =
                hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(local_map.capacity())
                    .saturating_add(map_key_heap_bytes);
            if let Some((rb, batch_bytes)) = admit_and_decode_scan_batch(
                scan_batch,
                &spec.raw_schema,
                &mut ctx,
                &mut worker_res,
                live_map_bytes,
            )? {
                consume_escape_batch(
                    &rb,
                    batch_bytes,
                    &spec.group_scan_cols,
                    &mut local_map,
                    &mut map_key_heap_bytes,
                    &mut worker_res,
                    attempt_cancel.as_ref(),
                )?;
                drop(rb);
                let retained =
                    hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(local_map.capacity())
                        .saturating_add(map_key_heap_bytes);
                worker_res.sync(retained)?;
            }
        }
    }

    while let Some(morsel) = initial_morsel
        .take()
        .or_else(|| scheduler.next_for_worker(worker_idx))
    {
        check_cancelled(attempt_cancel.as_ref())?;
        let open_fut = spec.vortex_source.open_scan_batches(
            Arc::clone(&object_store),
            &spec.file_scan_config,
            morsel.group_idx,
            morsel.file,
        )?;
        let mut batch_stream = match &attempt_cancel {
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
            let next_item = match &attempt_cancel {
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
            #[cfg(test)]
            let _active_guard = ActiveWorkerGuard::enter(&stats);
            let live_map_bytes =
                hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(local_map.capacity())
                    .saturating_add(map_key_heap_bytes);
            if let Some((rb, batch_bytes)) = admit_and_decode_scan_batch(
                scan_batch,
                &spec.raw_schema,
                &mut ctx,
                &mut worker_res,
                live_map_bytes,
            )? {
                consume_escape_batch(
                    &rb,
                    batch_bytes,
                    &spec.group_scan_cols,
                    &mut local_map,
                    &mut map_key_heap_bytes,
                    &mut worker_res,
                    attempt_cancel.as_ref(),
                )?;
                drop(rb);
                let retained =
                    hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(local_map.capacity())
                        .saturating_add(map_key_heap_bytes);
                worker_res.sync(retained)?;
            }
        }
    }

    let retained = hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(local_map.capacity())
        .saturating_add(map_key_heap_bytes);
    worker_res.sync_exact(retained)?;
    Ok((local_map, map_key_heap_bytes, worker_res))
}

/// Scans all selected files in two phases: Phase A locks up to `spec.limit`
/// candidate groups within a bounded pilot budget while counting pilot rows
/// exactly once; if `K` groups lock, Phase B fans out all remaining work across
/// bounded parallel `JoinSet` workers with fixed-key-first prepared-tile
/// rejection. If fewer than `K` groups are found within the pilot budget and
/// remaining work exists, execution transitions cleanly to parallel grouping
/// with exact single-count semantics.
///
/// Admits initial table backing, newly locked candidate keys, and output Arrow
/// buffers against [`FusedReservation`] BEFORE allocation and returns the live
/// reservation so the output stream keeps Arrow buffers charged until drop.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, memory
/// exhaustion, or Arrow batch construction failure.
async fn execute_unordered_limit(
    spec: Arc<FusedUnorderedLimitSpec>,
    context: Arc<TaskContext>,
    metrics: &ExecutionPlanMetricsSet,
    partition: usize,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>)> {
    execute_unordered_limit_inner(spec, context, metrics, partition)
        .await
        .map(|(batch, res, _matcher)| (batch, res))
}

/// Test-only return payload carrying Phase B instrumentation counters.
#[cfg(test)]
type PhaseBStatsOut = Option<Arc<PhaseBStats>>;
/// Zero-sized unit return payload in non-test builds.
#[cfg(not(test))]
type PhaseBStatsOut = ();

/// Empty Phase B instrumentation payload for early-exit paths in tests.
#[cfg(test)]
const EMPTY_PHASE_B_STATS: PhaseBStatsOut = None;
/// Empty Phase B instrumentation payload for early-exit paths in non-test builds.
#[cfg(not(test))]
const EMPTY_PHASE_B_STATS: PhaseBStatsOut = ();

/// Internal implementation of [`execute_unordered_limit`] returning Phase B
/// instrumentation stats in tests so unit tests can verify prepared-tile
/// consumption, fixed-key rejection, and simultaneous worker overlap.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, scan/decode error, memory
/// exhaustion, or Arrow batch construction failure.
async fn execute_unordered_limit_inner(
    spec: Arc<FusedUnorderedLimitSpec>,
    context: Arc<TaskContext>,
    metrics: &ExecutionPlanMetricsSet,
    partition: usize,
) -> DataFusionResult<(RecordBatch, Option<FusedReservation>, PhaseBStatsOut)> {
    if spec.limit == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
            EMPTY_PHASE_B_STATS,
        ));
    }

    let pool = Arc::clone(context.memory_pool());
    let attempt_cancel = crate::oracle::bindings::bindings_for_task(&context)
        .ok()
        .and_then(|lock| lock.get().map(|b| b.grant().cancellation.clone()));
    let worker_cancel = attempt_cancel
        .as_ref()
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    let _worker_cancel_guard = CancelOnDropGuard(worker_cancel.clone());

    crate::oracle::vortex_scan::bind_source_attempt_context(
        &spec.vortex_source,
        Some(worker_cancel.clone()),
        Some(Arc::clone(&pool)),
    );

    let total_files: usize = spec
        .file_scan_config
        .file_groups
        .iter()
        .map(|g| g.files().len())
        .sum();
    if total_files == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
            EMPTY_PHASE_B_STATS,
        ));
    }

    let target_partitions = context.session_config().target_partitions().max(1);
    let seed_bytes = target_partitions.saturating_mul(size_of::<(
        usize,
        Option<VortexBatchStream>,
        Option<Morsel>,
    )>());
    let mut sched_res = FusedReservation::new("FusedUnorderedLimitExec[morsel_schedule]", &pool);
    let scheduler = Arc::new(MorselScheduler::try_new_reserved(
        &spec.file_scan_config,
        target_partitions,
        seed_bytes,
        &mut sched_res,
    )?);
    let object_store = context
        .runtime_env()
        .object_store(&spec.file_scan_config.object_store_url)?;
    let decoded_onpair_cache = context
        .session_config()
        .get_extension::<crate::storage::DecodedOnPairCache>();
    let vx_session = spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let locked_vec_stride = size_of::<Vec<CompositeKeyVal>>().saturating_add(size_of::<i64>());
    let init_cap = spec.limit.min(1024);
    let initial_pilot_fixed =
        init_cap
            .saturating_mul(locked_vec_stride)
            .saturating_add(hash_map_backing_bytes::<Vec<CompositeKeyVal>, usize>(
                init_cap,
            ));
    let mut reservation = FusedReservation::new("FusedUnorderedLimitExec", &pool);
    reservation.sync_exact(initial_pilot_fixed)?;

    // Phase A (Bounded Pilot): lock up to `spec.limit` distinct candidate
    // groups within `PILOT_MAX_MORSELS` / `PILOT_MAX_ROWS` while counting every
    // row of each pilot-scanned batch exactly once.
    // Track `locked_key_heap_bytes` and `pilot_map_key_heap_bytes` separately
    // so `reservation.sync` never drops the live `pilot_map` copy charge before
    // `drop(pilot_map)`.
    let mut locked_keys: Vec<Vec<CompositeKeyVal>> = Vec::with_capacity(init_cap);
    let mut pilot_counts: Vec<i64> = Vec::with_capacity(init_cap);
    let mut pilot_map: HashMap<Vec<CompositeKeyVal>, usize> = HashMap::with_capacity(init_cap);
    let mut locked_key_heap_bytes: usize = 0;
    let mut pilot_map_key_heap_bytes: usize = 0;
    let mut pilot_leftover_stream: Option<VortexBatchStream> = None;
    let mut pilot_morsels_scanned: usize = 0;
    let mut pilot_rows_scanned: usize = 0;

    while locked_keys.len() < spec.limit
        && pilot_morsels_scanned < PILOT_MAX_MORSELS
        && pilot_rows_scanned < PILOT_MAX_ROWS
    {
        check_cancelled(Some(&worker_cancel))?;
        let Some(morsel) = scheduler.pop_pilot() else {
            break;
        };
        pilot_morsels_scanned = pilot_morsels_scanned.saturating_add(1);
        let open_fut = spec.vortex_source.open_scan_batches(
            Arc::clone(&object_store),
            &spec.file_scan_config,
            morsel.group_idx,
            morsel.file,
        )?;
        let mut batch_stream = tokio::select! {
            biased;
            () = worker_cancel.cancelled() => {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            res = open_fut => res?,
        };
        loop {
            let next_item = tokio::select! {
                biased;
                () = worker_cancel.cancelled() => {
                    return Err(DataFusionError::Execution("query cancelled".to_owned()));
                }
                item = batch_stream.next() => item,
            };
            let Some(item) = next_item else {
                break;
            };
            let scan_batch = item?;
            let live_pilot_bytes = locked_keys
                .capacity()
                .saturating_mul(size_of::<Vec<CompositeKeyVal>>())
                .saturating_add(pilot_counts.capacity().saturating_mul(size_of::<i64>()))
                .saturating_add(hash_map_backing_bytes::<Vec<CompositeKeyVal>, usize>(
                    pilot_map.capacity(),
                ))
                .saturating_add(locked_key_heap_bytes)
                .saturating_add(pilot_map_key_heap_bytes);
            let Some((rb, batch_bytes)) = admit_and_decode_scan_batch(
                scan_batch,
                &spec.raw_schema,
                &mut ctx,
                &mut reservation,
                live_pilot_bytes,
            )?
            else {
                continue;
            };
            let row_fixed_key_bytes = spec
                .group_scan_cols
                .len()
                .saturating_mul(size_of::<CompositeKeyVal>());

            for row in 0..rb.num_rows() {
                if (row & CANCEL_POLL_ROW_MASK) == 0 {
                    check_cancelled(Some(&worker_cancel))?;
                }
                if locked_keys.len() <= LINEAR_PRIMARY_FILTER_MAX {
                    if let Some(slot) =
                        find_matching_group_in_rb(&rb, row, &spec.group_scan_cols, &locked_keys)?
                    {
                        pilot_counts[slot] = pilot_counts[slot].saturating_add(1);
                        continue;
                    }
                    if locked_keys.len() >= spec.limit {
                        continue;
                    }
                }

                let row_varlen_bytes: usize = spec
                    .group_scan_cols
                    .iter()
                    .map(|&(scan_col, _)| arrow_varlen_byte_len(rb.column(scan_col).as_ref(), row))
                    .sum();
                let live_pilot_bytes = locked_keys
                    .capacity()
                    .saturating_mul(size_of::<Vec<CompositeKeyVal>>())
                    .saturating_add(pilot_counts.capacity().saturating_mul(size_of::<i64>()))
                    .saturating_add(hash_map_backing_bytes::<Vec<CompositeKeyVal>, usize>(
                        pilot_map.capacity(),
                    ))
                    .saturating_add(locked_key_heap_bytes)
                    .saturating_add(pilot_map_key_heap_bytes);
                // Pre-admit both fixed slots and owned string/binary payload bytes BEFORE copying,
                // keeping `batch_bytes` continuously charged while `rb` is live.
                reservation.sync(
                    live_pilot_bytes
                        .saturating_add(batch_bytes)
                        .saturating_add(row_fixed_key_bytes)
                        .saturating_add(row_varlen_bytes),
                )?;
                let mut key = Vec::with_capacity(spec.group_scan_cols.len());
                for &(scan_col, _) in &spec.group_scan_cols {
                    key.push(extract_composite_key_val(
                        rb.column(scan_col).as_ref(),
                        row,
                    )?);
                }
                if let Some(&slot) = pilot_map.get(&key) {
                    pilot_counts[slot] = pilot_counts[slot].saturating_add(1);
                } else if locked_keys.len() < spec.limit {
                    let extra = composite_key_owned_bytes(&key, key.capacity());
                    let next_locked_heap = locked_key_heap_bytes.saturating_add(extra);
                    let next_map_heap = pilot_map_key_heap_bytes.saturating_add(extra);
                    let projected_vec_cap = if locked_keys.len() >= locked_keys.capacity() {
                        locked_keys.capacity().saturating_mul(2).max(16)
                    } else {
                        locked_keys.capacity()
                    };
                    let projected_map_cap = if pilot_map.len() >= pilot_map.capacity() {
                        pilot_map.capacity().saturating_mul(2).max(16)
                    } else {
                        pilot_map.capacity()
                    };
                    // Admit BOTH `locked_keys` and the temporary `pilot_map` copy BEFORE cloning/inserting,
                    // keeping `batch_bytes` continuously charged while `rb` is live.
                    let projected_pilot_bytes = projected_vec_cap
                        .saturating_mul(locked_vec_stride)
                        .saturating_add(hash_map_backing_bytes::<Vec<CompositeKeyVal>, usize>(
                            projected_map_cap,
                        ))
                        .saturating_add(next_locked_heap)
                        .saturating_add(next_map_heap)
                        .saturating_add(batch_bytes);
                    reservation.sync(projected_pilot_bytes)?;
                    locked_key_heap_bytes = next_locked_heap;
                    pilot_map_key_heap_bytes = next_map_heap;
                    let slot = locked_keys.len();
                    pilot_map.insert(key.clone(), slot);
                    locked_keys.push(key);
                    pilot_counts.push(1);
                }
            }
            pilot_rows_scanned = pilot_rows_scanned.saturating_add(rb.num_rows());
            drop(rb);
            let live_pilot_after = locked_keys
                .capacity()
                .saturating_mul(size_of::<Vec<CompositeKeyVal>>())
                .saturating_add(pilot_counts.capacity().saturating_mul(size_of::<i64>()))
                .saturating_add(hash_map_backing_bytes::<Vec<CompositeKeyVal>, usize>(
                    pilot_map.capacity(),
                ))
                .saturating_add(locked_key_heap_bytes)
                .saturating_add(pilot_map_key_heap_bytes);
            reservation.sync(live_pilot_after)?;

            if locked_keys.len() >= spec.limit || pilot_rows_scanned >= PILOT_MAX_ROWS {
                // Remaining batches in this stream have not been read yet; hand
                // them directly to worker 0 so every row is counted once.
                pilot_leftover_stream = Some(batch_stream);
                break;
            }
        }
    }

    // Seed remaining work (unread batches of the pilot morsel + remaining morsels).
    let mut seeds: Vec<(usize, Option<VortexBatchStream>, Option<Morsel>)> =
        Vec::with_capacity(target_partitions);
    for worker_idx in 0..target_partitions {
        let initial_stream = if worker_idx == 0 {
            pilot_leftover_stream.take()
        } else {
            None
        };
        let initial_morsel = if initial_stream.is_some() {
            None
        } else {
            scheduler.next_for_worker(worker_idx)
        };
        if initial_stream.is_some() || initial_morsel.is_some() {
            seeds.push((worker_idx, initial_stream, initial_morsel));
        }
    }

    // Pilot escape path: fewer than `spec.limit` groups were discovered within
    // the bounded serial pilot budget and remaining work still exists. Fan out
    // all remaining work across parallel grouping workers and merge counts with
    // exact single-count semantics before truncating to `spec.limit`.
    if locked_keys.len() < spec.limit && !seeds.is_empty() {
        #[cfg(test)]
        let escape_stats = Arc::new(PhaseBStats::default());
        #[cfg(test)]
        {
            escape_stats
                .pilot_morsels_scanned
                .store(pilot_morsels_scanned, AtomicOrdering::Relaxed);
            escape_stats.pilot_escaped.store(1, AtomicOrdering::Relaxed);
        }

        let mut join_set: JoinSet<EscapeWorkerResult> = JoinSet::new();
        for (worker_idx, initial_stream, initial_morsel) in seeds {
            let scheduler = Arc::clone(&scheduler);
            let spec = Arc::clone(&spec);
            let object_store = Arc::clone(&object_store);
            let pool = Arc::clone(&pool);
            let cancel = Some(worker_cancel.clone());
            #[cfg(test)]
            let stats_w = Arc::clone(&escape_stats);
            join_set.spawn(run_parallel_escape_worker(
                worker_idx,
                initial_stream,
                initial_morsel,
                scheduler,
                spec,
                object_store,
                pool,
                cancel,
                #[cfg(test)]
                stats_w,
            ));
        }

        let merge_res: DataFusionResult<()> = async {
            while let Some(joined) = join_set.join_next().await {
                let (worker_map, mut worker_key_bytes, mut worker_res) =
                    joined.map_err(|e| {
                        DataFusionError::Execution(format!(
                            "FusedUnorderedLimitExec escape worker task failed: {e}"
                        ))
                    })??;
                let worker_backing =
                    hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(worker_map.capacity());
                for (key, cnt) in worker_map {
                    let key_bytes = composite_key_owned_bytes(&key, key.capacity());
                    worker_key_bytes = worker_key_bytes.saturating_sub(key_bytes);
                    worker_res.sync_exact(worker_backing.saturating_add(worker_key_bytes))?;
                    if let Some(&slot) = pilot_map.get(&key) {
                        pilot_counts[slot] = pilot_counts[slot].saturating_add(cnt);
                    } else {
                        let next_locked_heap = locked_key_heap_bytes.saturating_add(key_bytes);
                        let next_map_heap = pilot_map_key_heap_bytes.saturating_add(key_bytes);
                        let projected_vec_cap = if locked_keys.len() >= locked_keys.capacity() {
                            locked_keys.capacity().saturating_mul(2).max(16)
                        } else {
                            locked_keys.capacity()
                        };
                        let projected_map_cap = if pilot_map.len() >= pilot_map.capacity() {
                            pilot_map.capacity().saturating_mul(2).max(16)
                        } else {
                            pilot_map.capacity()
                        };
                        let projected_bytes = projected_vec_cap
                            .saturating_mul(locked_vec_stride)
                            .saturating_add(hash_map_backing_bytes::<Vec<CompositeKeyVal>, usize>(
                                projected_map_cap,
                            ))
                            .saturating_add(next_locked_heap)
                            .saturating_add(next_map_heap);
                        reservation.sync(projected_bytes)?;
                        locked_key_heap_bytes = next_locked_heap;
                        pilot_map_key_heap_bytes = next_map_heap;
                        let slot = locked_keys.len();
                        pilot_map.insert(key.clone(), slot);
                        locked_keys.push(key);
                        pilot_counts.push(cnt);
                    }
                }
                drop(worker_res);
            }
            Ok(())
        }
        .await;
        if let Err(err) = merge_res {
            worker_cancel.cancel();
            abort_and_drain_join_set(&mut join_set).await;
            return Err(err);
        }

        drop(scheduler);
        drop(sched_res);
        drop(pilot_map);
        locked_keys.truncate(spec.limit);
        pilot_counts.truncate(spec.limit);

        let emitted_groups = locked_keys.len();
        if emitted_groups > 0 {
            record_unordered_limit_locked_groups(metrics, partition, emitted_groups);
        }
        if emitted_groups == 0 {
            return Ok((
                RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
                None,
                #[cfg(test)]
                Some(escape_stats),
                #[cfg(not(test))]
                (),
            ));
        }

        let rows: Vec<(Vec<CompositeKeyVal>, i64)> =
            locked_keys.into_iter().zip(pilot_counts).collect();
        let retained_rows_bytes = rows
            .capacity()
            .saturating_mul(size_of::<(Vec<CompositeKeyVal>, i64)>())
            .saturating_add(
                rows.iter()
                    .map(|(k, _)| composite_key_owned_bytes(k, k.capacity()))
                    .sum::<usize>(),
            );
        let est_output_bytes =
            estimate_unordered_limit_output_bytes(&rows, &spec.output_col_map, &spec.output_schema);
        reservation.sync_exact(retained_rows_bytes.saturating_add(est_output_bytes))?;

        let mut columns: Vec<ArrayRef> = Vec::with_capacity(spec.output_col_map.len());
        for (out_idx, mapping) in spec.output_col_map.iter().enumerate() {
            let out_dt = spec.output_schema.field(out_idx).data_type();
            let col: ArrayRef = match mapping {
                TwoPassOutputCol::CountStar => {
                    let vals: Vec<i64> = rows.iter().map(|(_, cnt)| *cnt).collect();
                    Arc::new(Int64Array::from(vals))
                }
                TwoPassOutputCol::GroupCol(pos) => emit_unordered_key_column(out_dt, &rows, *pos)?,
            };
            columns.push(col);
        }
        let batch = RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
            .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
        drop(rows);
        reservation.sync_exact(batch.get_array_memory_size())?;
        #[cfg(test)]
        let out_stats = Some(escape_stats);
        #[cfg(not(test))]
        let out_stats = ();
        return Ok((batch, Some(reservation), out_stats));
    }

    drop(pilot_map);

    let locked_groups = locked_keys.len();
    if locked_groups > 0 {
        record_unordered_limit_locked_groups(metrics, partition, locked_groups);
    }
    if locked_groups == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
            EMPTY_PHASE_B_STATS,
        ));
    }

    // Reconcile reservation to ONLY `locked_keys` + `pilot_counts` + matcher
    // structures after dropping `pilot_map`.
    let table_bytes = locked_keys
        .capacity()
        .saturating_mul(size_of::<Vec<CompositeKeyVal>>())
        .saturating_add(pilot_counts.capacity().saturating_mul(size_of::<i64>()))
        .saturating_add(locked_key_heap_bytes);
    let est_matcher_bytes = locked_groups
        .saturating_mul(size_of::<i64>() + size_of::<Vec<usize>>() + size_of::<usize>() * 4)
        .saturating_add(spec.group_scan_cols.len().saturating_mul(32));
    reservation.sync_exact(table_bytes.saturating_add(est_matcher_bytes))?;

    // Phase B (Parallel completion): fan out all remaining work across
    // `W <= target_partitions.min(available_work)` workers.
    let matcher = Arc::new(LockedGroupMatcher::new(
        spec.group_scan_cols.clone(),
        locked_keys,
    ));
    let (phase_b_source, phase_b_config, pushed_primary_pred) = matcher
        .primary_fixed
        .as_ref()
        .and_then(|filter| build_phase_b_primary_pushdown(&spec, filter, &worker_cancel, &pool))
        .map_or_else(
            || {
                (
                    Arc::clone(&spec.vortex_source),
                    Arc::new(spec.file_scan_config.clone()),
                    false,
                )
            },
            |(vs, fsc)| (vs, Arc::new(fsc), true),
        );
    #[cfg(test)]
    {
        matcher
            .stats
            .pilot_morsels_scanned
            .store(pilot_morsels_scanned, AtomicOrdering::Relaxed);
        matcher
            .stats
            .phase_b_predicate_pushed
            .store(usize::from(pushed_primary_pred), AtomicOrdering::Relaxed);
    }
    #[cfg(not(test))]
    let _ = pushed_primary_pred;
    let shared_dicts = Arc::new(SharedProbeDictCache::new(
        &pool,
        decoded_onpair_cache,
        Some(worker_cancel.clone()),
    ));

    let mut join_set: JoinSet<DataFusionResult<(Vec<i64>, FusedReservation)>> = JoinSet::new();
    for (worker_idx, initial_stream, initial_morsel) in seeds {
        let scheduler = Arc::clone(&scheduler);
        let spec = Arc::clone(&spec);
        let phase_b_source = Arc::clone(&phase_b_source);
        let phase_b_config = Arc::clone(&phase_b_config);
        let matcher = Arc::clone(&matcher);
        let object_store = Arc::clone(&object_store);
        let shared_dicts = Arc::clone(&shared_dicts);
        let pool = Arc::clone(&pool);
        let cancel = Some(worker_cancel.clone());
        join_set.spawn(run_phase_b_worker(
            worker_idx,
            initial_stream,
            initial_morsel,
            scheduler,
            spec,
            phase_b_source,
            phase_b_config,
            matcher,
            object_store,
            shared_dicts,
            pool,
            cancel,
        ));
    }

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok((worker_counts, _worker_res))) => {
                for (dst, &src) in pilot_counts.iter_mut().zip(&worker_counts) {
                    *dst = dst.saturating_add(src);
                }
            }
            Ok(Err(err)) => {
                worker_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(err);
            }
            Err(join_err) => {
                worker_cancel.cancel();
                abort_and_drain_join_set(&mut join_set).await;
                return Err(DataFusionError::Execution(format!(
                    "FusedUnorderedLimitExec worker task failed: {join_err}"
                )));
            }
        }
    }

    drop(scheduler);
    drop(sched_res);

    #[cfg(test)]
    let stats_snapshot = Arc::new(PhaseBStats {
        prepared_tiles: AtomicUsize::new(
            matcher.stats.prepared_tiles.load(AtomicOrdering::Relaxed),
        ),
        rows_rejected_on_fixed_key: AtomicUsize::new(
            matcher
                .stats
                .rows_rejected_on_fixed_key
                .load(AtomicOrdering::Relaxed),
        ),
        secondary_probes: AtomicUsize::new(
            matcher.stats.secondary_probes.load(AtomicOrdering::Relaxed),
        ),
        secondary_spans_peeled: AtomicUsize::new(
            matcher
                .stats
                .secondary_spans_peeled
                .load(AtomicOrdering::Relaxed),
        ),
        in_flight_workers: AtomicUsize::new(
            matcher
                .stats
                .in_flight_workers
                .load(AtomicOrdering::Relaxed),
        ),
        peak_concurrent_workers: AtomicUsize::new(
            matcher
                .stats
                .peak_concurrent_workers
                .load(AtomicOrdering::Relaxed),
        ),
        pilot_morsels_scanned: AtomicUsize::new(
            matcher
                .stats
                .pilot_morsels_scanned
                .load(AtomicOrdering::Relaxed),
        ),
        pilot_escaped: AtomicUsize::new(0),
        phase_b_predicate_pushed: AtomicUsize::new(
            matcher
                .stats
                .phase_b_predicate_pushed
                .load(AtomicOrdering::Relaxed),
        ),
        phase_b_rows_received: AtomicUsize::new(
            matcher
                .stats
                .phase_b_rows_received
                .load(AtomicOrdering::Relaxed),
        ),
    });

    // All Phase B workers have joined, so refcount is 1: move `locked_keys`
    // out without cloning.
    let owned_locked_keys = match Arc::try_unwrap(matcher) {
        Ok(m) => m.locked_keys,
        Err(arc) => arc.locked_keys.clone(),
    };
    let rows: Vec<(Vec<CompositeKeyVal>, i64)> =
        owned_locked_keys.into_iter().zip(pilot_counts).collect();
    let est_output_bytes =
        estimate_unordered_limit_output_bytes(&rows, &spec.output_col_map, &spec.output_schema);
    // Admit Arrow output buffers BEFORE allocating output columns.
    reservation.sync_exact(table_bytes.saturating_add(est_output_bytes))?;

    let mut columns: Vec<ArrayRef> = Vec::with_capacity(spec.output_col_map.len());
    for (out_idx, mapping) in spec.output_col_map.iter().enumerate() {
        let out_dt = spec.output_schema.field(out_idx).data_type();
        let col: ArrayRef = match mapping {
            TwoPassOutputCol::CountStar => {
                let vals: Vec<i64> = rows.iter().map(|(_, cnt)| *cnt).collect();
                Arc::new(Int64Array::from(vals))
            }
            TwoPassOutputCol::GroupCol(pos) => emit_unordered_key_column(out_dt, &rows, *pos)?,
        };
        columns.push(col);
    }

    let batch = RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    drop(rows);
    reservation.sync_exact(batch.get_array_memory_size())?;
    #[cfg(test)]
    let out_stats = Some(stats_snapshot);
    #[cfg(not(test))]
    let out_stats = ();
    Ok((batch, Some(reservation), out_stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::StringArray;
    use arrow::datatypes::{Field, Schema};
    use datafusion::datasource::listing::{
        ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
    };
    use datafusion::execution::runtime_env::RuntimeEnvBuilder;
    use datafusion::prelude::{SessionConfig, SessionContext};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjPath;
    use url::Url;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::io::object_store::ObjectStoreWrite;
    use vortex_datafusion::VortexFormat;

    /// Proves that `FusedUnorderedLimitExec` admits output Arrow buffers
    /// against `FusedReservation` and retains that reservation inside the
    /// returned stream until stream drop.
    #[tokio::test]
    async fn unordered_limit_exec_retains_output_reservation_until_stream_drop() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![Field::new("key", DataType::Utf8, false)]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(StringArray::from(vec![
                "alpha_group",
                "beta_group",
                "alpha_group",
            ]))],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjPath::from("ulim_exec/part-0.vortex");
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

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://ulim-exec/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(1),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://ulim-exec/ulim_exec/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let plan = ctx
            .sql("SELECT key, COUNT(*) FROM t GROUP BY key LIMIT 1")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let exec = if fused.downcast_ref::<FusedUnorderedLimitExec>().is_some() {
            fused
        } else {
            fused
                .children()
                .into_iter()
                .find(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some())
                .cloned()
                .expect("expected FusedUnorderedLimitExec in fused plan")
        };

        let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute");
        let out = stream.next().await.expect("batch").expect("ok batch");
        assert_eq!(out.num_rows(), 1);
        assert!(out.get_array_memory_size() > 0);
        assert!(
            ctx.runtime_env().memory_pool.reserved() >= out.get_array_memory_size(),
            "FusedUnorderedLimitExec output Arrow buffers must remain charged while stream is alive"
        );
        drop(stream);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }

    /// Like-for-like Q17 proof (Class B + Class C):
    /// 1. Multi-file `(UserID: Int64, SearchPhrase: Utf8)` table executes across
    ///    parallel Phase B `JoinSet` workers (`W = 1, 2, 4`), proving simultaneous
    ///    active-worker overlap (`peak_concurrent_workers >= 2`) and cross-width
    ///    result parity.
    /// 2. Phase A locks `LIMIT 2` candidate groups from the pilot morsel and
    ///    counts pilot rows **exactly once** (never double-counting).
    /// 3. Phase B scans `UserID` via [`PreparedPrimitive<i64>`] tiles and
    ///    rejects non-matching `UserID` rows BEFORE probing or peeling
    ///    `SearchPhrase`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unordered_limit_parallel_fixed_key_first_skips_strings_and_counts_pilot_once() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));

        let mut expected_alpha = 0_i64;
        let mut expected_beta = 0_i64;
        for idx in 0..8_i64 {
            let mut users: Vec<i64> = Vec::with_capacity(8192);
            let mut phrases: Vec<String> = Vec::with_capacity(8192);
            for _ in 0..3 {
                users.push(100);
                phrases.push("alpha".to_owned());
                expected_alpha += 1;
            }
            for _ in 0..2 {
                users.push(200);
                phrases.push("beta".to_owned());
                expected_beta += 1;
            }
            for _ in 0..2 {
                users.push(100);
                phrases.push("other".to_owned());
            }
            for i in 0..8185_i64 {
                users.push(10_000 + (idx * 10_000) + ((i * 7919) % 9_973));
                phrases.push(format!("miss_{idx}_{i}"));
            }

            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(users)),
                    Arc::new(StringArray::from(phrases)),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("q17_par/part-{idx}.vortex"));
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

        let mut expected_sorted = vec![
            ((100_i64, "alpha".to_owned()), expected_alpha),
            ((200_i64, "beta".to_owned()), expected_beta),
        ];
        expected_sorted.sort();

        let mut baseline_rows: Option<Vec<((i64, String), i64)>> = None;
        let mut max_peak_concurrent = 0usize;
        for width in [1_usize, 2, 4] {
            let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
            runtime.register_object_store(
                &Url::parse("memory://q17-par/").expect("url"),
                Arc::clone(&store),
            );
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(width),
                runtime,
            );
            let format = Arc::new(VortexFormat::new(session.clone()));
            let opts = ListingOptions::new(format).with_file_extension(".vortex");
            let table_url = ListingTableUrl::parse("memory://q17-par/q17_par/").expect("url");
            let table = Arc::new(
                ListingTable::try_new(
                    ListingTableConfig::new(table_url)
                        .with_listing_options(opts)
                        .with_schema(Arc::clone(&schema)),
                )
                .expect("table"),
            );
            ctx.register_table("hits", table).expect("register");

            let plan = ctx
                .sql("SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 2")
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan);
            let exec = if let Some(e) = fused.downcast_ref::<FusedUnorderedLimitExec>() {
                e
            } else {
                fused
                    .children()
                    .into_iter()
                    .find_map(|c| c.downcast_ref::<FusedUnorderedLimitExec>())
                    .expect("expected FusedUnorderedLimitExec")
            };

            let metrics = ExecutionPlanMetricsSet::new();
            let (batch, res, stats) =
                execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
                    .await
                    .expect("execute");
            let stats = stats.expect("Phase B stats returned");

            assert_eq!(batch.num_rows(), 2, "width={width}");
            let uids = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("user_id");
            let phrases = batch
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("search_phrase");
            let cnts = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count");

            let mut got_rows: Vec<((i64, String), i64)> = (0..batch.num_rows())
                .map(|r| ((uids.value(r), phrases.value(r).to_owned()), cnts.value(r)))
                .collect();
            got_rows.sort();
            assert_eq!(
                got_rows, expected_sorted,
                "width={width}: exact full-table counts must match ground truth (pilot rows counted once)"
            );
            if let Some(ref base) = baseline_rows {
                assert_eq!(
                    &got_rows, base,
                    "width={width} must produce identical output to W=1"
                );
            } else {
                baseline_rows = Some(got_rows);
            }

            let tiles = stats.prepared_tiles.load(AtomicOrdering::Relaxed);
            let pushed = stats.phase_b_predicate_pushed.load(AtomicOrdering::Relaxed);
            let received = stats.phase_b_rows_received.load(AtomicOrdering::Relaxed);
            let sec_probes = stats.secondary_probes.load(AtomicOrdering::Relaxed);
            let in_flight = stats.in_flight_workers.load(AtomicOrdering::Relaxed);
            let peak_concurrent = stats.peak_concurrent_workers.load(AtomicOrdering::Relaxed);
            assert_eq!(in_flight, 0, "all workers must drain before completion");
            assert_eq!(
                pushed, 1,
                "width={width}: Phase B must push locked primary-key IN (...) predicate into VortexSource"
            );
            assert!(
                tiles > 0,
                "width={width}: Phase B must scan UserID via PreparedPrimitive<i64> tiles"
            );
            assert!(
                received < 256,
                "width={width}: Phase B pushdown must eliminate >99.5% of non-matching rows in VortexSource before decoding, got {received} rows"
            );
            assert!(
                sec_probes <= 64,
                "width={width}: fixed-key-first rejection must only probe secondary strings on fixed-key hits, got {sec_probes}"
            );
            max_peak_concurrent = max_peak_concurrent.max(peak_concurrent);

            drop(res);
            assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
        }
        assert!(
            max_peak_concurrent >= 2,
            "Phase B must achieve simultaneous multi-worker overlap (peak_concurrent_workers >= 2), got {max_peak_concurrent}"
        );
    }

    /// Class D proof: tight `GreedyMemoryPool` fails pre-admission cleanly
    /// BOTH in Phase A (64 B) AND in-flight during Phase B worker startup
    /// (after Phase A locks groups), draining all workers and settling to 0 B.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unordered_limit_tight_memory_pool_rejects_and_releases_to_zero() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));
        for idx in 0..3_usize {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(vec![1, 2, 3])),
                    Arc::new(StringArray::from(vec!["a", "b", "c"])),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("ulim_oom/part-{idx}.vortex"));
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

        for (label, pool_bytes) in [("phase_a_64b", 64_usize), ("phase_b_8kib", 8 * 1024)] {
            let tight_pool = Arc::new(datafusion::execution::memory_pool::GreedyMemoryPool::new(
                pool_bytes,
            ));
            let runtime = RuntimeEnvBuilder::new()
                .with_memory_pool(tight_pool)
                .build_arc()
                .expect("runtime");
            runtime.register_object_store(
                &Url::parse("memory://ulim-oom/").expect("url"),
                Arc::clone(&store),
            );
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(2),
                runtime,
            );
            let format = Arc::new(VortexFormat::new(session.clone()));
            let opts = ListingOptions::new(format).with_file_extension(".vortex");
            let table_url = ListingTableUrl::parse("memory://ulim-oom/ulim_oom/").expect("url");
            let table = Arc::new(
                ListingTable::try_new(
                    ListingTableConfig::new(table_url)
                        .with_listing_options(opts)
                        .with_schema(Arc::clone(&schema)),
                )
                .expect("table"),
            );
            ctx.register_table("t", table).expect("register");

            let plan = ctx
                .sql("SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2")
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan);
            let exec = if fused.downcast_ref::<FusedUnorderedLimitExec>().is_some() {
                fused
            } else {
                fused
                    .children()
                    .into_iter()
                    .find(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some())
                    .cloned()
                    .expect("expected FusedUnorderedLimitExec")
            };

            let mut stream = exec.execute(0, ctx.task_ctx()).expect("execute");
            let res = stream.next().await.expect("item");
            assert!(
                res.is_err(),
                "{label}: tight {pool_bytes}-byte MemoryPool must reject pre-admission"
            );
            drop(stream);
            assert_eq!(
                ctx.runtime_env().memory_pool.reserved(),
                0,
                "{label}: MemoryPool reservation must drain and settle to 0 after OOM failure"
            );
        }
    }

    /// Class D proof: in-flight cancellation via attempt `CancellationToken`
    /// while Phase B workers are paused inside real object-store I/O with live
    /// reservations exercises the production `tokio::select!` cancellation
    /// path, aborts and drains all workers, and settles `MemoryPool` to 0.
    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn unordered_limit_cancellation_drains_workers_and_settles_to_zero() {
        /// ObjectStore wrapper that signals once a Phase B part read begins and
        /// parks that read so the test can fire real in-flight cancellation.
        #[derive(Debug)]
        struct GatedCancelStore {
            /// Backing in-memory object store holding the written Vortex parts.
            inner: Arc<InMemory>,
            /// Notifier fired when a Phase B worker begins reading a non-pilot part.
            phase_b_started: Arc<tokio::sync::Notify>,
            /// Armed after planning so Phase A reads normally while Phase B parks.
            gate_active: Arc<std::sync::atomic::AtomicBool>,
        }

        impl std::fmt::Display for GatedCancelStore {
            fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
                write!(f, "GatedCancelStore")
            }
        }

        #[async_trait::async_trait]
        impl ObjectStore for GatedCancelStore {
            async fn put_opts(
                &self,
                location: &ObjPath,
                payload: object_store::PutPayload,
                opts: object_store::PutOptions,
            ) -> object_store::Result<object_store::PutResult> {
                self.inner.put_opts(location, payload, opts).await
            }

            async fn put_multipart_opts(
                &self,
                location: &ObjPath,
                opts: object_store::PutMultipartOptions,
            ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
                self.inner.put_multipart_opts(location, opts).await
            }

            async fn get_opts(
                &self,
                location: &ObjPath,
                options: object_store::GetOptions,
            ) -> object_store::Result<object_store::GetResult> {
                if self.gate_active.load(AtomicOrdering::SeqCst)
                    && !location.as_ref().ends_with("part-0.vortex")
                {
                    self.phase_b_started.notify_waiters();
                    futures_util::future::pending::<()>().await;
                }
                self.inner.get_opts(location, options).await
            }

            async fn get_ranges(
                &self,
                location: &ObjPath,
                ranges: &[std::ops::Range<u64>],
            ) -> object_store::Result<Vec<bytes::Bytes>> {
                if self.gate_active.load(AtomicOrdering::SeqCst)
                    && !location.as_ref().ends_with("part-0.vortex")
                {
                    self.phase_b_started.notify_waiters();
                    futures_util::future::pending::<()>().await;
                }
                self.inner.get_ranges(location, ranges).await
            }

            fn delete_stream(
                &self,
                locations: BoxStream<'static, object_store::Result<ObjPath>>,
            ) -> BoxStream<'static, object_store::Result<ObjPath>> {
                self.inner.delete_stream(locations)
            }

            fn list(
                &self,
                prefix: Option<&ObjPath>,
            ) -> BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
                self.inner.list(prefix)
            }

            async fn list_with_delimiter(
                &self,
                prefix: Option<&ObjPath>,
            ) -> object_store::Result<object_store::ListResult> {
                self.inner.list_with_delimiter(prefix).await
            }

            async fn copy_opts(
                &self,
                from: &ObjPath,
                to: &ObjPath,
                options: object_store::CopyOptions,
            ) -> object_store::Result<()> {
                self.inner.copy_opts(from, to, options).await
            }
        }

        let inner = Arc::new(InMemory::new());
        let phase_b_started = Arc::new(tokio::sync::Notify::new());
        let gate_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let store: Arc<dyn ObjectStore> = Arc::new(GatedCancelStore {
            inner: Arc::clone(&inner),
            phase_b_started: Arc::clone(&phase_b_started),
            gate_active: Arc::clone(&gate_active),
        });
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));
        for idx in 0..4_usize {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
                    Arc::new(StringArray::from(vec!["a", "b", "c", "d"])),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("ulim_cancel/part-{idx}.vortex"));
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

        let cancel = CancellationToken::new();
        let mut grant = crate::oracle::bindings::OracleExecutionGrant::for_test(
            wyrd_spec::vala::api::QueryClass::Interactive,
        );
        grant.cancellation = cancel.clone();
        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        );
        let bound_task_ctx = crate::oracle::bindings::bind_test_session(
            SessionConfig::new().with_target_partitions(2),
            Arc::clone(&pool),
            grant,
        );
        bound_task_ctx.runtime_env().register_object_store(
            &Url::parse("memory://ulim-cancel/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            bound_task_ctx.runtime_env(),
        );

        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://ulim-cancel/ulim_cancel/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        ctx.register_table("t", table).expect("register");

        let plan = ctx
            .sql("SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let exec = if fused.downcast_ref::<FusedUnorderedLimitExec>().is_some() {
            fused
        } else {
            fused
                .children()
                .into_iter()
                .find(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some())
                .cloned()
                .expect("expected FusedUnorderedLimitExec")
        };

        // Enable the Phase B I/O gate after planning so Phase A completes on
        // part-0 and Phase B workers park inside real `open_scan_batches` I/O
        // with live reservations.
        gate_active.store(true, AtomicOrdering::SeqCst);
        let notified = phase_b_started.notified();
        let mut stream = exec
            .execute(0, Arc::clone(&bound_task_ctx))
            .expect("execute");
        let exec_handle = tokio::spawn(async move {
            let res = stream.next().await;
            drop(stream);
            res
        });

        notified.await;
        assert!(
            pool.reserved() > 0,
            "Phase B workers must hold live reservations before cancellation fires"
        );
        cancel.cancel();

        let res = exec_handle.await.expect("join exec handle").expect("item");
        assert!(
            res.is_err(),
            "in-flight cancellation must abort FusedUnorderedLimitExec via production select!"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "MemoryPool reservation must drain and settle to 0 after in-flight cancellation"
        );
    }

    /// Proves that when `< K` distinct groups exist across many files, Phase A
    /// stops after its bounded pilot morsel budget instead of scanning all
    /// files serially, fans out the remaining files across parallel workers,
    /// and produces exact single-counted group totals with 0-byte settlement.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unordered_limit_pilot_escape_fans_out_parallel_and_counts_once() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));

        // 8 files, only 3 distinct groups total while LIMIT 10 (> 3).
        // Group (30, "gamma") only appears in files 4..8 to prove newly
        // discovered groups after Phase A are counted completely and accurately.
        let mut expected_alpha = 0_i64;
        let mut expected_beta = 0_i64;
        let mut expected_gamma = 0_i64;
        for idx in 0..8_usize {
            let mut users = Vec::with_capacity(2048);
            let mut phrases = Vec::with_capacity(2048);
            for r in 0..2048_usize {
                if r % 2 == 0 {
                    users.push(10);
                    phrases.push("alpha");
                    expected_alpha += 1;
                } else if idx >= 4 && r % 4 == 1 {
                    users.push(30);
                    phrases.push("gamma");
                    expected_gamma += 1;
                } else {
                    users.push(20);
                    phrases.push("beta");
                    expected_beta += 1;
                }
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(users)),
                    Arc::new(StringArray::from(phrases)),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("pilot_escape/part-{idx}.vortex"));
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

        let mut expected_sorted = vec![
            ((10_i64, "alpha".to_owned()), expected_alpha),
            ((20_i64, "beta".to_owned()), expected_beta),
            ((30_i64, "gamma".to_owned()), expected_gamma),
        ];
        expected_sorted.sort();

        let mut max_peak_concurrent = 0usize;
        for width in [1_usize, 2, 4] {
            let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
            runtime.register_object_store(
                &Url::parse("memory://pilot-esc/").expect("url"),
                Arc::clone(&store),
            );
            let ctx = SessionContext::new_with_config_rt(
                SessionConfig::new().with_target_partitions(width),
                runtime,
            );
            let format = Arc::new(VortexFormat::new(session.clone()));
            let opts = ListingOptions::new(format).with_file_extension(".vortex");
            let table_url =
                ListingTableUrl::parse("memory://pilot-esc/pilot_escape/").expect("url");
            let table = Arc::new(
                ListingTable::try_new(
                    ListingTableConfig::new(table_url)
                        .with_listing_options(opts)
                        .with_schema(Arc::clone(&schema)),
                )
                .expect("table"),
            );
            ctx.register_table("hits", table).expect("register");

            let plan = ctx
                .sql("SELECT user_id, search_phrase, COUNT(*) FROM hits GROUP BY user_id, search_phrase LIMIT 10")
                .await
                .expect("sql")
                .create_physical_plan()
                .await
                .expect("plan");
            let fused = super::super::planner::fuse_vortex_plans(plan);
            let exec = if let Some(e) = fused.downcast_ref::<FusedUnorderedLimitExec>() {
                e
            } else {
                fused
                    .children()
                    .into_iter()
                    .find_map(|c| c.downcast_ref::<FusedUnorderedLimitExec>())
                    .expect("expected FusedUnorderedLimitExec")
            };

            let metrics = ExecutionPlanMetricsSet::new();
            let (batch, res, stats) =
                execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
                    .await
                    .expect("execute");
            let stats = stats.expect("escape stats returned");

            assert_eq!(
                stats.pilot_morsels_scanned.load(AtomicOrdering::Relaxed),
                PILOT_MAX_MORSELS,
                "width={width}: Phase A must stop after PILOT_MAX_MORSELS instead of scanning all 8 files serially"
            );
            assert_eq!(
                stats.pilot_escaped.load(AtomicOrdering::Relaxed),
                1,
                "width={width}: Phase A must transition to parallel escape when < K groups found"
            );
            assert_eq!(
                stats.in_flight_workers.load(AtomicOrdering::Relaxed),
                0,
                "width={width}: all escape workers must drain"
            );
            max_peak_concurrent = max_peak_concurrent
                .max(stats.peak_concurrent_workers.load(AtomicOrdering::Relaxed));

            let uids = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("user_id");
            let phrases = batch
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("search_phrase");
            let cnts = batch
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count");
            let mut got_rows: Vec<((i64, String), i64)> = (0..batch.num_rows())
                .map(|r| ((uids.value(r), phrases.value(r).to_owned()), cnts.value(r)))
                .collect();
            got_rows.sort();
            assert_eq!(
                got_rows, expected_sorted,
                "width={width}: pilot escape must produce exact single-counted totals across all 8 files"
            );

            drop(res);
            assert_eq!(
                ctx.runtime_env().memory_pool.reserved(),
                0,
                "width={width}: MemoryPool must settle to 0 after dropping output reservation"
            );
        }
        assert!(
            max_peak_concurrent >= 2,
            "pilot escape must execute concurrently across workers (peak_concurrent_workers >= 2), got {max_peak_concurrent}"
        );
    }

    /// Proves that dropping an active [`FusedUnorderedLimitExec`] stream while
    /// concurrent Phase B workers are overlapped at a real `Barrier` and
    /// holding live `FusedReservation`s immediately cancels `worker_cancel` via
    /// `CancelOnDropGuard` (WITHOUT cancelling any external parent token),
    /// drains all workers, and settles the `MemoryPool` to 0 bytes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unordered_limit_active_stream_drop_cancels_workers_and_settles_memory_to_zero() {
        use super::super::test_support::ControlledObjectStore;

        /// Routes `part-0.vortex` (Phase A pilot) directly to `inner` and
        /// routes Phase B parts through `controlled` so concurrent Phase B
        /// workers overlap at a `Barrier` and park while holding live memory.
        #[derive(Debug)]
        struct PhaseBControlledStore {
            /// Underlying store serving planning and Phase A pilot reads.
            inner: Arc<dyn ObjectStore>,
            /// Barrier + park store serving Phase B worker reads.
            controlled: Arc<ControlledObjectStore>,
        }

        impl PhaseBControlledStore {
            /// Returns the target store for `location`.
            fn route(&self, location: &ObjPath) -> &dyn ObjectStore {
                if location.as_ref().ends_with("part-0.vortex") {
                    self.inner.as_ref()
                } else {
                    self.controlled.as_ref()
                }
            }
        }

        impl fmt::Display for PhaseBControlledStore {
            fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
                f.write_str("PhaseBControlledStore")
            }
        }

        #[async_trait::async_trait]
        impl ObjectStore for PhaseBControlledStore {
            async fn put_opts(
                &self,
                location: &ObjPath,
                payload: object_store::PutPayload,
                opts: object_store::PutOptions,
            ) -> object_store::Result<object_store::PutResult> {
                self.inner.put_opts(location, payload, opts).await
            }

            async fn put_multipart_opts(
                &self,
                location: &ObjPath,
                opts: object_store::PutMultipartOptions,
            ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
                self.inner.put_multipart_opts(location, opts).await
            }

            async fn get_opts(
                &self,
                location: &ObjPath,
                options: object_store::GetOptions,
            ) -> object_store::Result<object_store::GetResult> {
                self.route(location).get_opts(location, options).await
            }

            async fn get_ranges(
                &self,
                location: &ObjPath,
                ranges: &[std::ops::Range<u64>],
            ) -> object_store::Result<Vec<bytes::Bytes>> {
                self.route(location).get_ranges(location, ranges).await
            }

            fn delete_stream(
                &self,
                locations: BoxStream<'static, object_store::Result<ObjPath>>,
            ) -> BoxStream<'static, object_store::Result<ObjPath>> {
                self.inner.delete_stream(locations)
            }

            fn list(
                &self,
                prefix: Option<&ObjPath>,
            ) -> BoxStream<'static, object_store::Result<object_store::ObjectMeta>> {
                self.inner.list(prefix)
            }

            async fn list_with_delimiter(
                &self,
                prefix: Option<&ObjPath>,
            ) -> object_store::Result<object_store::ListResult> {
                self.inner.list_with_delimiter(prefix).await
            }

            async fn copy_opts(
                &self,
                from: &ObjPath,
                to: &ObjPath,
                options: object_store::CopyOptions,
            ) -> object_store::Result<()> {
                self.inner.copy_opts(from, to, options).await
            }
        }

        let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));
        for idx in 0..4_usize {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
                    Arc::new(StringArray::from(vec!["a", "b", "c", "d"])),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("ulim_drop/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&inner), &path)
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

        // Plan against the raw in-memory store so listing does not hit the barrier.
        let plan_runtime = RuntimeEnvBuilder::new().build_arc().expect("plan runtime");
        plan_runtime.register_object_store(
            &Url::parse("memory://ulim-drop/").expect("url"),
            Arc::clone(&inner),
        );
        let plan_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            plan_runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://ulim-drop/ulim_drop/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");
        let plan = plan_ctx
            .sql("SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let exec = if fused.downcast_ref::<FusedUnorderedLimitExec>().is_some() {
            fused
        } else {
            fused
                .children()
                .into_iter()
                .find(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some())
                .cloned()
                .expect("expected FusedUnorderedLimitExec")
        };

        // Execute with a plain `SessionContext` (NO external parent cancellation token)
        // backed by a `ControlledObjectStore` barrier + park gate for Phase B.
        let park_ready = Arc::new(tokio::sync::Notify::new());
        let (_park_tx, park_rx) = tokio::sync::watch::channel(false);
        let controlled = Arc::new(
            ControlledObjectStore::with_overlap_barrier(Arc::clone(&inner), 2).with_park_gate(
                2,
                Arc::clone(&park_ready),
                park_rx,
            ),
        );
        let gated_store: Arc<dyn ObjectStore> = Arc::new(PhaseBControlledStore {
            inner: Arc::clone(&inner),
            controlled: Arc::clone(&controlled),
        });
        let pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        );
        let exec_runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&pool))
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &Url::parse("memory://ulim-drop/").expect("url"),
            gated_store,
        );
        let exec_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            exec_runtime,
        );
        let task_ctx = exec_ctx.task_ctx();

        let notified = park_ready.notified();
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
        let stream_task = tokio::spawn(async move {
            let mut stream = exec.execute(0, task_ctx).expect("execute");
            tokio::select! {
                biased;
                _ = drop_rx => {
                    drop(stream);
                }
                _ = stream.next() => {
                    panic!("stream must remain parked at Phase B barrier until dropped");
                }
            }
        });

        notified.await;
        assert!(
            controlled.peak_active() >= 2,
            "at least 2 Phase B workers must overlap concurrently at the barrier"
        );
        assert!(
            pool.reserved() > 0,
            "Phase B workers must hold live reservations before active stream drop"
        );

        let _ = drop_tx.send(());
        stream_task.await.expect("join stream drop task");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while (controlled.current_active() != 0 || pool.reserved() != 0)
            && tokio::time::Instant::now() < deadline
        {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            controlled.current_active(),
            0,
            "all Phase B worker I/O tasks must drain after active stream drop"
        );
        assert_eq!(
            pool.reserved(),
            0,
            "MemoryPool must settle to 0 after active stream drop without external parent cancel"
        );
    }

    /// Verifies that `FusedUnorderedLimitExec` pre-admits [`MorselScheduler`]
    /// and its worker `seeds` vector against `MemoryPool` BEFORE allocating or
    /// opening any pilot/worker scan, returning `ResourcesExhausted` from
    /// `FusedUnorderedLimitExec[morsel_schedule]` with zero object-store reads
    /// and settling the pool back to 0.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unordered_limit_scheduling_pre_admission_oom_refuses_before_worker_allocation() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));
        let inner: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        for idx in 0..4_i64 {
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(vec![idx, idx + 100])),
                    Arc::new(StringArray::from(vec!["alpha", "beta"])),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("ulim_sched_oom/part-{idx}.vortex"));
            let mut writer = ObjectStoreWrite::new(Arc::clone(&inner), &path)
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

        let plan_runtime = RuntimeEnvBuilder::new().build_arc().expect("plan runtime");
        plan_runtime.register_object_store(
            &Url::parse("memory://ulim-sched-oom/").expect("url"),
            Arc::clone(&inner),
        );
        let plan_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(4),
            plan_runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url =
            ListingTableUrl::parse("memory://ulim-sched-oom/ulim_sched_oom/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");
        let plan = plan_ctx
            .sql("SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        assert!(
            fused.downcast_ref::<FusedUnorderedLimitExec>().is_some()
                || fused
                    .children()
                    .into_iter()
                    .any(|c| c.downcast_ref::<FusedUnorderedLimitExec>().is_some()),
            "expected FusedUnorderedLimitExec"
        );

        let tight_pool: Arc<dyn MemoryPool> = Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(256),
        );
        let controlled = Arc::new(
            crate::oracle::fused::test_support::ControlledObjectStore::with_overlap_barrier(
                Arc::clone(&inner),
                0,
            ),
        );
        let exec_runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&tight_pool))
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &Url::parse("memory://ulim-sched-oom/").expect("url"),
            Arc::clone(&controlled) as Arc<dyn ObjectStore>,
        );
        let exec_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(4),
            exec_runtime,
        );

        let res = datafusion::physical_plan::collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
        assert!(
            matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
            "expected ResourcesExhausted on scheduling pre-admission, got {res:?}"
        );
        assert_eq!(
            controlled.peak_active(),
            0,
            "scheduling pre-admission OOM must refuse before any worker opens or reads a file"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "MemoryPool must settle to 0 after scheduling pre-admission OOM"
        );
    }

    /// Proves that `admit_and_decode_scan_batch` and `FusedUnorderedLimitExec`
    /// pre-admit a decoded-size upper bound BEFORE calling `execute_arrow`,
    /// refusing expansion-heavy Vortex inputs (tiny encoded `ConstantArray`
    /// expanding to multi-MiB Arrow `Utf8` buffers) with `ResourcesExhausted`
    /// before Arrow decoding allocates, and reconciling to exact
    /// `RecordBatch::get_array_memory_size()` when admitted.
    ///
    /// # Panics
    ///
    /// Panics if pre-admission fails to reject before `execute_arrow` allocates,
    /// if `peak_reserved` exceeds the pool budget, or if `pool.reserved()` does
    /// not settle to zero.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unordered_limit_execute_arrow_expansion_pre_admission_refuses_before_decode() {
        use arrow::datatypes::Field;
        use datafusion::datasource::listing::{
            ListingOptions, ListingTable, ListingTableConfig, ListingTableUrl,
        };
        use datafusion::execution::runtime_env::RuntimeEnvBuilder;
        use datafusion::prelude::{SessionConfig, SessionContext};
        use object_store::ObjectStoreExt as _;
        use object_store::memory::InMemory;
        use object_store::path::Path as ObjectPath;
        use url::Url;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::ConstantArray;
        use vortex::scalar::Scalar;
        use vortex_datafusion::VortexFormat;

        use crate::oracle::fused::test_support::PeakTrackingPool;
        use crate::oracle::vortex_scan::oracle_vortex_session;

        // Part 1: Direct expansion-sensitive pre-admission proof on a tiny
        // ConstantArray (16 KiB string repeated 256 times -> ~16 KiB encoded,
        // > 4 MiB decoded Arrow Utf8).
        let schema = Arc::new(arrow::datatypes::Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));
        let rows = 256_usize;
        let wide_str = "A".repeat(16 * 1024);
        let id_col = ConstantArray::new(Scalar::from(7_i64), rows).into_array();
        let str_col = ConstantArray::new(Scalar::from(wide_str.as_str()), rows).into_array();
        let struct_arr = StructArray::try_new(
            ["user_id", "search_phrase"].into(),
            vec![id_col, str_col],
            rows,
            Validity::NonNullable,
        )
        .expect("struct array")
        .into_array();
        assert!(
            struct_arr.nbytes() < 32 * 1024,
            "encoded ConstantArray struct must be tiny (< 32 KiB), got {} B",
            struct_arr.nbytes()
        );

        let est = estimate_scan_batch_decoded_bytes(
            &VortexScanBatch::Vortex(struct_arr.clone()),
            &schema,
        );
        assert!(
            est >= rows * 16 * 1024,
            "decoded upper bound must reflect full ConstantArray expansion (>= {} B), got {est} B",
            rows * 16 * 1024
        );

        let session = oracle_vortex_session();
        let mut ctx = session.create_execution_ctx();
        let tight_limit = 128 * 1024_usize;
        let tight_pool = Arc::new(PeakTrackingPool::new(Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(tight_limit),
        )));
        let pool_dyn: Arc<dyn MemoryPool> = Arc::clone(&tight_pool) as Arc<dyn MemoryPool>;
        {
            let mut res = FusedReservation::new("test_ulim_expansion", &pool_dyn);
            reset_execute_arrow_entries();
            let err = admit_and_decode_scan_batch(
                VortexScanBatch::Vortex(struct_arr.clone()),
                &schema,
                &mut ctx,
                &mut res,
                0,
            )
            .expect_err("expansion-heavy Vortex batch must be refused BEFORE execute_arrow");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
            assert_eq!(
                execute_arrow_entries(),
                0,
                "ResourcesExhausted must fire strictly BEFORE execute_arrow allocates"
            );
            assert!(
                tight_pool.peak_reserved() <= tight_limit,
                "peak_reserved ({}) must not exceed tight limit ({tight_limit})",
                tight_pool.peak_reserved()
            );
        }
        assert_eq!(
            tight_pool.reserved(),
            0,
            "pool must settle to 0 after refusal"
        );

        // Under a generous pool, admission succeeds, enters `execute_arrow`,
        // and reconciles to exact `RecordBatch::get_array_memory_size()`.
        let gen_pool = Arc::new(PeakTrackingPool::new(Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        )));
        let gen_dyn: Arc<dyn MemoryPool> = Arc::clone(&gen_pool) as Arc<dyn MemoryPool>;
        {
            let mut res = FusedReservation::new("test_ulim_reconcile", &gen_dyn);
            let base = 4096_usize;
            res.sync_exact(base).expect("base reserve");
            reset_execute_arrow_entries();
            let (rb, actual_bytes) = admit_and_decode_scan_batch(
                VortexScanBatch::Vortex(struct_arr),
                &schema,
                &mut ctx,
                &mut res,
                base,
            )
            .expect("generous pool admission")
            .expect("non-empty batch");
            assert!(
                execute_arrow_entries() > 0,
                "generous pool admission must enter execute_arrow"
            );
            assert_eq!(actual_bytes, rb.get_array_memory_size());
            assert_eq!(
                res.reserved(),
                base + actual_bytes,
                "reservation must reconcile to exact base + batch.get_array_memory_size()"
            );
        }
        assert_eq!(gen_pool.reserved(), 0, "generous pool must settle to 0");

        // Part 2: End-to-end FusedUnorderedLimitExec over a highly compressible
        // Vortex file (64 rows of 32 KiB repeated 'A' -> tiny on-disk file,
        // ~2 MiB decoded Arrow batch) fails with ResourcesExhausted under a
        // 128 KiB pool and settles to 0.
        let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let ids: Vec<i64> = (0..64_i64).collect();
        let phrases: Vec<String> = (0..64).map(|_| "A".repeat(32 * 1024)).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(arrow::array::StringArray::from(phrases)),
            ],
        )
        .expect("batch");
        let arr = session
            .arrow()
            .from_arrow_record_batch(batch.clone(), &batch.schema())
            .expect("arrow to vortex");
        let path = ObjectPath::from("ulim_exp_oom/part-0.vortex");
        let mut writer = vortex::io::object_store::ObjectStoreWrite::new(Arc::clone(&inner), &path)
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

        let meta = inner.head(&path).await.expect("head");
        assert!(
            meta.size < 64 * 1024,
            "compressed Vortex file should be far smaller than the 128 KiB pool (< 64 KiB vs 2 MiB decoded), got {} B",
            meta.size
        );

        let plan_runtime = RuntimeEnvBuilder::new().build_arc().expect("plan runtime");
        plan_runtime.register_object_store(
            &Url::parse("memory://ulim-exp-oom/").expect("url"),
            Arc::clone(&inner),
        );
        let plan_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(1),
            plan_runtime,
        );
        let format = Arc::new(VortexFormat::new(session));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table_url = ListingTableUrl::parse("memory://ulim-exp-oom/ulim_exp_oom/").expect("url");
        let table = Arc::new(
            ListingTable::try_new(
                ListingTableConfig::new(table_url)
                    .with_listing_options(opts)
                    .with_schema(Arc::clone(&schema)),
            )
            .expect("table"),
        );
        plan_ctx.register_table("t", table).expect("register");
        let plan = plan_ctx
            .sql("SELECT user_id, search_phrase, COUNT(*) FROM t GROUP BY user_id, search_phrase LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);

        let e2e_limit = 128 * 1024_usize;
        let e2e_pool = Arc::new(PeakTrackingPool::new(Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(e2e_limit),
        )));
        let exec_runtime = RuntimeEnvBuilder::new()
            .with_memory_pool(Arc::clone(&e2e_pool) as Arc<dyn MemoryPool>)
            .build_arc()
            .expect("exec runtime");
        exec_runtime.register_object_store(
            &Url::parse("memory://ulim-exp-oom/").expect("url"),
            Arc::clone(&inner),
        );
        let exec_ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(1),
            exec_runtime,
        );

        let res = datafusion::physical_plan::collect(Arc::clone(&fused), exec_ctx.task_ctx()).await;
        assert!(
            matches!(res, Err(DataFusionError::ResourcesExhausted(_))),
            "expected ResourcesExhausted for expansion-heavy pilot decode, got {res:?}"
        );
        assert!(
            e2e_pool.peak_reserved() <= e2e_limit,
            "e2e peak_reserved ({}) must not exceed budget ({e2e_limit})",
            e2e_pool.peak_reserved()
        );
        assert_eq!(
            e2e_pool.reserved(),
            0,
            "e2e MemoryPool must settle to 0 after refusal"
        );
    }

    /// Proves that `estimate_scan_batch_decoded_bytes` uses a true worst-case
    /// `max_value_bytes * num_rows` upper bound (not average dictionary value
    /// width) for skewed `DictArray` inputs: 65,536 rows selecting mostly one
    /// 4 KiB string among 256 dictionary entries (where average width would
    /// underestimate at ~1.1 MiB) is refused with `ResourcesExhausted` strictly
    /// BEFORE `execute_arrow` (`execute_arrow_entries() == 0`), while a
    /// generous-pool control enters `execute_arrow` (`> 0`) and reconciles to
    /// exact `RecordBatch::get_array_memory_size()`.
    ///
    /// # Panics
    ///
    /// Panics if the decoded upper bound underestimates the skewed dictionary,
    /// if refusal enters `execute_arrow`, if `peak_reserved` exceeds the pool
    /// ceiling, or if the generous-pool control fails to enter `execute_arrow`.
    #[test]
    fn unordered_limit_skewed_dictionary_pre_admission_refuses_before_execute_arrow() {
        use arrow::datatypes::Field;
        use vortex::array::IntoArray as _;
        use vortex::array::arrays::{ConstantArray, DictArray, PrimitiveArray, VarBinViewArray};
        use vortex::buffer::Buffer;
        use vortex::scalar::Scalar;

        use crate::oracle::fused::test_support::PeakTrackingPool;
        use crate::oracle::vortex_scan::oracle_vortex_session;

        let schema = Arc::new(arrow::datatypes::Schema::new(vec![
            Field::new("user_id", DataType::Int64, false),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));

        // 256 dictionary entries: entry 0 is 4 KiB, entries 1..256 are 1 byte.
        // Average width is ~17 B, but 65,536 rows mostly referencing entry 0
        // decode to ~256 MiB in Arrow `Utf8`.
        let mut dict_entries: Vec<String> = Vec::with_capacity(256);
        dict_entries.push("W".repeat(4096));
        for _ in 1..256 {
            dict_entries.push("x".to_owned());
        }
        let dict_values = VarBinViewArray::from_iter_str(dict_entries).into_array();

        let rows = 65_536_usize;
        let codes: Vec<u16> = (0..rows)
            .map(|i| {
                if i % 256 == 0 {
                    u16::try_from(i / 256).expect("code fits in u16")
                } else {
                    0_u16
                }
            })
            .collect();
        let codes_arr =
            PrimitiveArray::new(Buffer::from(codes), Validity::NonNullable).into_array();
        let dict_col = DictArray::try_new(codes_arr, dict_values.clone())
            .expect("skewed dict array")
            .into_array();
        let id_col = ConstantArray::new(Scalar::from(1_i64), rows).into_array();
        let struct_arr = StructArray::try_new(
            ["user_id", "search_phrase"].into(),
            vec![id_col, dict_col],
            rows,
            Validity::NonNullable,
        )
        .expect("skewed struct array")
        .into_array();

        let est = estimate_scan_batch_decoded_bytes(
            &VortexScanBatch::Vortex(struct_arr.clone()),
            &schema,
        );
        assert!(
            est >= rows * 4096,
            "skewed dictionary upper bound must reflect max_value_bytes * num_rows (>= {} B), got {est} B",
            rows * 4096
        );

        // An 8 MiB pool would have PASSED an average-width estimate (~1.1 MiB)
        // and exploded to ~256 MiB inside `execute_arrow`. The true upper bound
        // refuses strictly BEFORE `execute_arrow`.
        let session = oracle_vortex_session();
        let mut ctx = session.create_execution_ctx();
        let tight_limit = 8 * 1024 * 1024_usize;
        let tight_pool = Arc::new(PeakTrackingPool::new(Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(tight_limit),
        )));
        let tight_dyn: Arc<dyn MemoryPool> = Arc::clone(&tight_pool) as Arc<dyn MemoryPool>;
        {
            let mut res = FusedReservation::new("test_ulim_skewed_dict", &tight_dyn);
            reset_execute_arrow_entries();
            let err = admit_and_decode_scan_batch(
                VortexScanBatch::Vortex(struct_arr),
                &schema,
                &mut ctx,
                &mut res,
                0,
            )
            .expect_err("skewed dictionary must be refused BEFORE execute_arrow");
            assert!(
                matches!(err, DataFusionError::ResourcesExhausted(_)),
                "expected ResourcesExhausted, got {err:?}"
            );
            assert_eq!(
                execute_arrow_entries(),
                0,
                "skewed-dictionary refusal must fire strictly BEFORE execute_arrow allocates"
            );
            assert!(
                tight_pool.peak_reserved() <= tight_limit,
                "peak_reserved ({}) must not exceed tight limit ({tight_limit})",
                tight_pool.peak_reserved()
            );
        }
        assert_eq!(
            tight_pool.reserved(),
            0,
            "tight pool must settle to 0 after skewed-dictionary refusal"
        );

        // Generous-pool control over the same skewed dictionary (512 rows ->
        // ~2 MiB upper bound under a 16 MiB pool): enters `execute_arrow` once
        // and reconciles to exact `RecordBatch::get_array_memory_size()`.
        let ctrl_rows = 512_usize;
        let ctrl_codes: Vec<u16> = (0..ctrl_rows)
            .map(|i| {
                if i % 64 == 0 {
                    u16::try_from(i / 64).expect("code fits in u16")
                } else {
                    0_u16
                }
            })
            .collect();
        let ctrl_dict = DictArray::try_new(
            PrimitiveArray::new(Buffer::from(ctrl_codes), Validity::NonNullable).into_array(),
            dict_values,
        )
        .expect("ctrl dict")
        .into_array();
        let ctrl_struct = StructArray::try_new(
            ["user_id", "search_phrase"].into(),
            vec![
                ConstantArray::new(Scalar::from(1_i64), ctrl_rows).into_array(),
                ctrl_dict,
            ],
            ctrl_rows,
            Validity::NonNullable,
        )
        .expect("ctrl struct")
        .into_array();

        let gen_pool = Arc::new(PeakTrackingPool::new(Arc::new(
            datafusion::execution::memory_pool::GreedyMemoryPool::new(16 * 1024 * 1024),
        )));
        let gen_dyn: Arc<dyn MemoryPool> = Arc::clone(&gen_pool) as Arc<dyn MemoryPool>;
        {
            let mut res = FusedReservation::new("test_ulim_skewed_dict_ctrl", &gen_dyn);
            reset_execute_arrow_entries();
            let (rb, actual_bytes) = admit_and_decode_scan_batch(
                VortexScanBatch::Vortex(ctrl_struct),
                &schema,
                &mut ctx,
                &mut res,
                0,
            )
            .expect("generous pool control")
            .expect("non-empty control batch");
            assert_eq!(
                execute_arrow_entries(),
                1,
                "generous pool control must enter execute_arrow once"
            );
            assert_eq!(actual_bytes, rb.get_array_memory_size());
            assert_eq!(res.reserved(), actual_bytes);
        }
        assert_eq!(gen_pool.reserved(), 0, "control pool must settle to 0");
    }

    /// Verifies Q17 Phase-B primary-key `IN (...)` pushdown skips non-matching
    /// files/granules in `VortexSource` while preserving exact counts, AND
    /// preserves `NULL` primary keys via `IS NULL OR col IN (...)`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unordered_limit_phase_b_pushdown_skips_non_matching_files_and_preserves_null_keys() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let session =
            crate::vortex::bifrost_session(vortex::io::runtime::tokio::TokioRuntime::current());
        let schema = Arc::new(Schema::new(vec![
            Field::new("user_id", DataType::Int64, true),
            Field::new("search_phrase", DataType::Utf8, false),
        ]));

        // Part 0 locks 2 candidate groups: `(NULL, "null_phrase")` and `(42, "hit_phrase")`.
        // Parts 1..4 contain mostly non-matching users (100_000..110_000), plus a few
        // `(NULL, "null_phrase")` and `(42, "hit_phrase")` hits in parts 1 and 3, and
        // ZERO matching users in parts 2 and 4.
        let mut expected_null = 0_i64;
        let mut expected_42 = 0_i64;
        for part in 0..5_i64 {
            let mut users: Vec<Option<i64>> = Vec::with_capacity(2048);
            let mut phrases: Vec<String> = Vec::with_capacity(2048);
            if part == 0 || part == 1 || part == 3 {
                for _ in 0..3 {
                    users.push(None);
                    phrases.push("null_phrase".to_owned());
                    expected_null += 1;
                }
                for _ in 0..4 {
                    users.push(Some(42));
                    phrases.push("hit_phrase".to_owned());
                    expected_42 += 1;
                }
                // Same user_id=42 with a different secondary phrase (must NOT be counted).
                users.push(Some(42));
                phrases.push("other_phrase".to_owned());
            }
            while users.len() < 2048 {
                let idx = i64::try_from(users.len()).expect("fits i64");
                users.push(Some(100_000 + part * 10_000 + idx));
                phrases.push(format!("miss_{part}_{idx}"));
            }

            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(users)),
                    Arc::new(StringArray::from(phrases)),
                ],
            )
            .expect("batch");
            let arr = session
                .arrow()
                .from_arrow_record_batch(batch.clone(), &batch.schema())
                .expect("arrow to vortex");
            let path = ObjPath::from(format!("q17_null_pushdown/part-{part}.vortex"));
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

        let runtime = RuntimeEnvBuilder::new().build_arc().expect("runtime");
        runtime.register_object_store(
            &Url::parse("memory://q17-null/").expect("url"),
            Arc::clone(&store),
        );
        let ctx = SessionContext::new_with_config_rt(
            SessionConfig::new().with_target_partitions(2),
            runtime,
        );
        let format = Arc::new(VortexFormat::new(session.clone()));
        let opts = ListingOptions::new(format).with_file_extension(".vortex");
        let table = ListingTable::try_new(
            ListingTableConfig::new(
                ListingTableUrl::parse("memory://q17-null/q17_null_pushdown/").expect("url"),
            )
            .with_listing_options(opts)
            .with_schema(Arc::clone(&schema)),
        )
        .expect("table");
        ctx.register_table("hits", Arc::new(table))
            .expect("register");

        let plan = ctx
            .sql("SELECT user_id, search_phrase, COUNT(*) AS c FROM hits GROUP BY user_id, search_phrase LIMIT 2")
            .await
            .expect("sql")
            .create_physical_plan()
            .await
            .expect("plan");
        let fused = super::super::planner::fuse_vortex_plans(plan);
        let exec = fused
            .downcast_ref::<FusedUnorderedLimitExec>()
            .or_else(|| {
                fused
                    .children()
                    .into_iter()
                    .find_map(|c| c.downcast_ref::<FusedUnorderedLimitExec>())
            })
            .expect("expected FusedUnorderedLimitExec");

        let metrics = ExecutionPlanMetricsSet::new();
        let (batch, res, stats) =
            execute_unordered_limit_inner(Arc::clone(&exec.spec), ctx.task_ctx(), &metrics, 0)
                .await
                .expect("execute");
        let stats = stats.expect("Phase B stats");

        assert_eq!(
            stats.phase_b_predicate_pushed.load(AtomicOrdering::Relaxed),
            1,
            "Phase B must push `col = 42 OR col IS NULL` into VortexSource"
        );
        let received = stats.phase_b_rows_received.load(AtomicOrdering::Relaxed);
        assert!(
            received < 128,
            "Phase B pushdown must skip non-matching files/rows even with NULL key locked, got {received} rows"
        );

        assert_eq!(batch.num_rows(), 2);
        let uids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("user_id");
        let phrases = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("search_phrase");
        let cnts = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("count");

        let mut got: Vec<(Option<i64>, String, i64)> = (0..batch.num_rows())
            .map(|r| {
                (
                    uids.is_valid(r).then(|| uids.value(r)),
                    phrases.value(r).to_owned(),
                    cnts.value(r),
                )
            })
            .collect();
        got.sort();
        let mut expected = vec![
            (None, "null_phrase".to_owned(), expected_null),
            (Some(42), "hit_phrase".to_owned(), expected_42),
        ];
        expected.sort();
        assert_eq!(
            got, expected,
            "NULL and non-NULL locked keys must match exact counts"
        );

        drop(res);
        assert_eq!(ctx.runtime_env().memory_pool.reserved(), 0);
    }
}
