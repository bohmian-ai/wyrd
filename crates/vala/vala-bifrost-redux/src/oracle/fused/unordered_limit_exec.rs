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

use std::collections::HashMap;
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use arrow::array::{
    Array, BooleanArray, Date32Array, Date64Array, Int8Array, Int16Array, Int32Array, Int64Array,
    RecordBatch, TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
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
use datafusion::physical_plan::metrics::{
    BaselineMetrics, Count, ExecutionPlanMetricsSet, MetricsSet,
};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use datafusion::scalar::ScalarValue;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Chunked, Struct, StructArray};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, VortexSessionExecute as _};
use vortex::encodings::fastlanes::{
    FL_CHUNK_SIZE, FastLanesChunkUnpack, PreparedPrimitive, PrimitiveTileScratch, TileValidity,
};
use vortex_datafusion::{VortexScanBatch, VortexSource};

use super::distinct_exec::scan_batch_to_record_batch;
use super::memory::{FusedReservation, RetainedBatchStream};
use super::top_k_scan::{
    SharedProbeDictCache, SpanProbeDictResolver, check_cancelled, prepared_primitive_aux_bytes,
};
use super::two_pass_exec::{CompositeKeyVal, TwoPassOutputCol, extract_composite_key_val};
use crate::oracle::vortex_engine::dict_eval::cache::hash_map_backing_bytes;
use crate::oracle::vortex_engine::morsel::{Morsel, MorselScheduler, file_scanned_bytes};
use crate::oracle::vortex_engine::unordered_limit::scan::VortexBatchStream;
use crate::oracle::vortex_engine::vector::{
    DecodedSegment, VortexColumn, peel_scan_batch, read_arrow_bytes,
};
use crate::oracle::vortex_engine::vector::{
    peel_chunked_and_slice, resolve_arrow_dict_entry, slice_validity, unwrap_prim_extension,
    unwrap_shared,
};

mod execution;
#[cfg(test)]
mod tests;

use execution::execute_unordered_limit;

/// Return payload of one parallel-escape grouping worker.
type EscapeWorkerResult =
    DataFusionResult<(HashMap<Vec<CompositeKeyVal>, i64>, usize, FusedReservation)>;

/// Maximum distinct primary fixed-key values checked via flat L1 linear scan
/// before switching to the existing group index for O(1) lookup.
const LINEAR_PRIMARY_FILTER_MAX: usize = 32;

/// Maximum distinct non-null locked primary keys pushed into Phase B's
/// [`VortexSource`] `IN (...)` predicate so Bloom filters and `Zoned` bounds
/// skip non-matching granules before decoding.
const PHASE_B_PUSHDOWN_MAX_KEYS: usize = 1024;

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
    /// Optional first-batch rendezvous for fixtures that require concurrent workers.
    overlap: std::sync::OnceLock<Arc<tests::BatchOverlap>>,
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
    /// `1` if Phase A escaped to parallel grouping when discovery stalled.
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
    async fn enter(stats: &'a PhaseBStats) -> Self {
        let active = stats.in_flight_workers.fetch_add(1, AtomicOrdering::SeqCst) + 1;
        stats
            .peak_concurrent_workers
            .fetch_max(active, AtomicOrdering::SeqCst);
        let guard = Self { stats };
        if let Some(overlap) = stats.overlap.get() {
            overlap.wait().await;
        }
        guard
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
                values,
                groups_by_val,
                ..
            } => {
                if values.len() <= LINEAR_PRIMARY_FILTER_MAX {
                    values.contains(&v)
                } else {
                    groups_by_val.contains_key(&v)
                }
            }
            Self::Unsigned { .. } => false,
        }
    }

    /// Fast-path membership test for an unsigned value in registers/L1.
    #[inline]
    fn contains_u64(&self, v: u64) -> bool {
        match self {
            Self::Unsigned {
                values,
                groups_by_val,
                ..
            } => {
                if values.len() <= LINEAR_PRIMARY_FILTER_MAX {
                    values.contains(&v)
                } else {
                    groups_by_val.contains_key(&v)
                }
            }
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
    /// Bounds cloned column descriptors, both secondary vectors and the
    /// primary index. Each group index belongs to exactly one list, including
    /// the null list. Four words per index cover either a singleton's minimum
    /// allocation or both generations during geometric list growth.
    fn backing_bytes(cols: &[(usize, DataType)], groups: usize) -> usize {
        let descriptors = cols.len().saturating_mul(size_of::<(usize, DataType)>());
        let primary = select_primary_fixed_col(cols).is_some();
        let secondary = cols.len() - usize::from(primary);
        let mut bytes =
            descriptors.saturating_add(secondary.saturating_mul(2 * size_of::<usize>()));
        if primary {
            bytes = bytes
                .saturating_add(hash_map_backing_bytes::<u64, Vec<usize>>(groups))
                .saturating_add(groups.saturating_mul(size_of::<u64>() + 4 * size_of::<usize>()));
        }
        bytes
    }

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
        let secondary = group_scan_cols.len() - usize::from(primary_pos.is_some());
        let mut secondary_positions = Vec::with_capacity(secondary);
        let mut secondary_scan_cols = Vec::with_capacity(secondary);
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
            let mut groups_by_val: HashMap<u64, Vec<usize>> =
                HashMap::with_capacity(locked_keys.len());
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
            PrimaryFixedFilter::Unsigned {
                scan_col,
                dt: dt.clone(),
                values,
                groups_by_val,
                null_groups,
            }
        }
        _ => {
            let mut values: Vec<i64> = Vec::with_capacity(locked_keys.len());
            let mut groups_by_val: HashMap<i64, Vec<usize>> =
                HashMap::with_capacity(locked_keys.len());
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
            PrimaryFixedFilter::Signed {
                scan_col,
                dt: dt.clone(),
                values,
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
    if matches!(array.data_type(), DataType::Dictionary(_, _)) {
        return match resolve_arrow_dict_entry(array, row) {
            Ok((values, Some(val_idx))) => read_arrow_bytes(values, val_idx).map_or(0, <[u8]>::len),
            Ok((_, None)) | Err(_) => 0,
        };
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
) -> DataFusionResult<usize> {
    let mut segments_scanned = 0usize;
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
        segments_scanned = segments_scanned.saturating_add(1);
        #[cfg(test)]
        let _active_guard = ActiveWorkerGuard::enter(&matcher.stats).await;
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
    Ok(segments_scanned)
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
/// Substrate diagnostic counter handles emitted by [`FusedUnorderedLimitExec`].
#[derive(Clone)]
struct UnorderedLimitSubstrateMetrics {
    /// Storage files opened across pilot and parallel workers.
    files_opened: Count,
    /// Physical scans built across pilot and parallel workers.
    scans_built: Count,
    /// Column segments scanned across pilot and parallel workers.
    segments_scanned: Count,
    /// Scheduled storage bytes scanned across pilot and parallel workers.
    bytes_read: Count,
}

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
    substrate: UnorderedLimitSubstrateMetrics,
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

    let mut w_files_opened = 0usize;
    let mut w_scans_built = 0usize;
    let mut w_segments_scanned = 0usize;
    let mut w_bytes_read = 0usize;

    // 1. Drain any remaining batches from the pilot morsel (worker 0 only).
    if let Some(mut stream) = initial_stream.take() {
        let segs = drain_phase_b_stream(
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
        w_segments_scanned = w_segments_scanned.saturating_add(segs);
    }

    // 2. Process the seeded initial morsel, then steal remaining morsels.
    while let Some(morsel) = initial_morsel
        .take()
        .or_else(|| scheduler.next_for_worker(worker_idx))
    {
        check_cancelled(attempt_cancel.as_ref())?;
        let morsel_units = morsel.units;
        w_files_opened = w_files_opened.saturating_add(1);
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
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
        let segs = drain_phase_b_stream(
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
        if segs == 0 {
            scheduler.record_skipped_for_worker(worker_idx, morsel_units);
        }
        w_segments_scanned = w_segments_scanned.saturating_add(segs);
    }

    substrate.files_opened.add(w_files_opened);
    substrate.scans_built.add(w_scans_built);
    substrate.segments_scanned.add(w_segments_scanned);
    substrate.bytes_read.add(w_bytes_read);

    resolver.retire_span();
    Ok((local_counts, worker_res))
}

/// Admits the replacement hash table while the old table, payloads and
/// any decoded batch are still live. Count maps only insert, never remove.
///
/// # Errors
/// Returns pool refusal before rehashing or publishing a new group.
fn reserve_count_entry<V>(
    map: &mut HashMap<Vec<CompositeKeyVal>, V>,
    reservation: &mut FusedReservation,
    live: usize,
) -> DataFusionResult<()> {
    if map.len() == map.capacity() {
        let replacement =
            hash_map_backing_bytes::<Vec<CompositeKeyVal>, V>(map.len().saturating_add(1));
        reservation.sync_exact(live.saturating_add(replacement))?;
        map.reserve(1);
    } else {
        reservation.sync(live)?;
    }
    Ok(())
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
            reserve_count_entry(
                local_map,
                worker_res,
                live_map_bytes
                    .saturating_add(batch_bytes)
                    .saturating_add(extra),
            )?;
            *map_key_heap_bytes = next_key_bytes;
            local_map.insert(key, 1);
        }
    }
    Ok(())
}

/// Runs one parallel-escape grouping worker when Phase A stops discovering
/// new keys before locking `K` distinct groups.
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
    substrate: UnorderedLimitSubstrateMetrics,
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
    let mut w_files_opened = 0usize;
    let mut w_scans_built = 0usize;
    let mut w_segments_scanned = 0usize;
    let mut w_bytes_read = 0usize;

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
            w_segments_scanned = w_segments_scanned.saturating_add(1);
            #[cfg(test)]
            let _active_guard = ActiveWorkerGuard::enter(&stats).await;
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
        let morsel_units = morsel.units;
        w_files_opened = w_files_opened.saturating_add(1);
        w_scans_built = w_scans_built.saturating_add(1);
        w_bytes_read = w_bytes_read.saturating_add(file_scanned_bytes(&morsel.file));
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
        let mut morsel_batches = 0usize;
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
            morsel_batches = morsel_batches.saturating_add(1);
            w_segments_scanned = w_segments_scanned.saturating_add(1);
            #[cfg(test)]
            let _active_guard = ActiveWorkerGuard::enter(&stats).await;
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
        if morsel_batches == 0 {
            scheduler.record_skipped_for_worker(worker_idx, morsel_units);
        }
    }

    substrate.files_opened.add(w_files_opened);
    substrate.scans_built.add(w_scans_built);
    substrate.segments_scanned.add(w_segments_scanned);
    substrate.bytes_read.add(w_bytes_read);

    let retained = hash_map_backing_bytes::<Vec<CompositeKeyVal>, i64>(local_map.capacity())
        .saturating_add(map_key_heap_bytes);
    worker_res.sync_exact(retained)?;
    Ok((local_map, map_key_heap_bytes, worker_res))
}
