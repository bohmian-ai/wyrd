//! [`FusedDistinctRidersExec`]: fused physical aggregate operator for exact
//! `COUNT(DISTINCT)` combined with ordinary aggregate riders (`SUM`,
//! `COUNT(*)`, `COUNT(col)`, `AVG`, `MIN`, `MAX`) over [`VortexSource`].
//!
//! Each execution owns fresh [`FusedDistinctAggregator`] state governed by the
//! query's [`datafusion::execution::memory_pool::MemoryPool`]. When
//! [`super::work_diagnostics_enabled`] is `false`, zero work-diagnostic counter
//! state is allocated or registered on the operator's `MetricsSet`.

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use arrow::array::{Array as _, ArrayRef, RecordBatch, StructArray, new_null_array};
use arrow::datatypes::{DataType, SchemaRef};
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::EquivalenceProperties;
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
use tokio_util::sync::CancellationToken;
use vortex::array::arrays::chunked::ChunkedArrayExt as _;
use vortex::array::arrays::dict::DictArraySlotsExt as _;
use vortex::array::arrays::extension::ExtensionArrayExt as _;
use vortex::array::arrays::slice::SliceArraySlotsExt as _;
use vortex::array::arrays::struct_::StructArrayExt as _;
use vortex::array::arrays::{Chunked, Dict, Extension, Slice, StructArray as VortexStructArray};
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef as VortexArrayRef, ExecutionCtx, VortexSessionExecute as _};
use vortex::arrow::ExecuteArrowExt as _;
use vortex::dtype::{DType, PType};
use vortex::encodings::fastlanes::{FL_CHUNK_SIZE, PreparedPrimitive, PrimitiveTileScratch};
use vortex::layout::arrays::shared::{Shared, SharedArrayExt as _};
use vortex::mask::Mask;
use vortex_datafusion::{VortexScanBatch, VortexSource};

use crate::storage::file_cache::{RetainedFlatDict, extract_retained_flat_dict};

use super::distinct::{
    FUSED_DISTINCT_RIDER_ROWS_METRIC, FusedDistinctAggregator, FusedDistinctSpec, TileColumn,
};
use super::memory::FusedReservation;
use super::scan::MIN_SCRATCH_RESERVATION_BYTES;
use super::spec::AggregateOutputMode;
use super::work_diagnostics_enabled;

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
    /// Exact Arrow output schema emitted by this operator.
    pub(crate) output_schema: SchemaRef,
    /// Whether [`Self::vortex_source`] carries a pushed-down filter predicate.
    pub(crate) has_filter: bool,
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
    /// DataFusion physical plan properties.
    properties: Arc<PlanProperties>,
    /// Per-execution metrics registry.
    metrics: ExecutionPlanMetricsSet,
    /// Optional unexecuted original child subtree retained ONLY when fused on a
    /// distributed Oracle worker so `datafusion-distributed` pre-order stage
    /// metric folding matches the serialized stage plan node count.
    metric_topology_child: Option<Arc<dyn ExecutionPlan>>,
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
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: None,
        }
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
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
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
        )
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
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child,
        }))
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            metric_topology_child: self.metric_topology_child.clone(),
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
        let schema = Arc::clone(&spec.output_schema);
        let baseline = BaselineMetrics::new(&self.metrics, partition);
        let partition_filter =
            (spec.distinct_spec.output_mode == AggregateOutputMode::Partial).then_some(partition);

        // Allocate REQ-011 work-diagnostic counter ONLY when explicitly opted
        // in via `WYRD_ORACLE_WORK_DIAGNOSTICS=1`.
        let diag_rider_rows = work_diagnostics_enabled().then(|| {
            MetricBuilder::new(&self.metrics).counter(FUSED_DISTINCT_RIDER_ROWS_METRIC, partition)
        });

        let fut = async move {
            let _timer = baseline.elapsed_compute().timer();
            let batch =
                execute_distinct_riders_scan(spec, context, partition_filter, diag_rider_rows)
                    .await?;
            baseline.record_output(batch.num_rows());
            Ok(batch)
        };

        Ok(Box::pin(RecordBatchStreamAdapter::new(
            schema,
            stream::once(fut),
        )))
    }
}

/// Converts one [`VortexScanBatch`] into an Arrow [`RecordBatch`] matching
/// `raw_schema`, returning `Ok(None)` for empty batches.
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

/// Executes the fused distinct+rider scan across all files (or only
/// `partition_filter`'s file group in `Partial` mode) and emits a single
/// [`RecordBatch`] matching `spec.output_schema`.
///
/// # Errors
///
/// Returns a [`DataFusionError`] on cancellation, object-store/Vortex scan
/// error, memory pool exhaustion, or Arrow batch construction error.
async fn execute_distinct_riders_scan(
    spec: Arc<FusedDistinctRidersSpec>,
    context: Arc<TaskContext>,
    partition_filter: Option<usize>,
    diag_rider_rows: Option<datafusion::physical_plan::metrics::Count>,
) -> DataFusionResult<RecordBatch> {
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
        .filter(|(group_idx, _)| partition_filter.is_none_or(|p| p == *group_idx))
        .flat_map(|(group_idx, group)| {
            group
                .files()
                .iter()
                .cloned()
                .map(move |file| (group_idx, file))
        })
        .collect();

    let mut aggregator = FusedDistinctAggregator::new(
        spec.distinct_spec.clone(),
        Arc::clone(&pool),
        diag_rider_rows,
    );

    if !files.is_empty() {
        let needed_cols = collect_needed_columns(&spec.distinct_spec);
        let scratch_bytes = estimate_tile_scratch_bytes(&needed_cols, &spec.raw_schema);
        let mut scratch_res = FusedReservation::new("FusedDistinctRidersExec::tile_scratch", &pool);
        scratch_res.sync_exact(scratch_bytes)?;
        let mut col_scratches: Vec<ColTileScratch> = needed_cols
            .iter()
            .map(|_| ColTileScratch::default())
            .collect();

        let object_store = context
            .runtime_env()
            .object_store(&spec.file_scan_config.object_store_url)?;
        let vx_session = spec.vortex_source.vortex_session().clone();
        let mut ctx = vx_session.create_execution_ctx();

        for (group_idx, file) in files {
            if attempt_cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(DataFusionError::Execution("query cancelled".to_owned()));
            }
            let open_fut = spec.vortex_source.open_scan_batches(
                Arc::clone(&object_store),
                &spec.file_scan_config,
                group_idx,
                file,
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
                consume_distinct_scan_batch(
                    scan_batch,
                    &spec.raw_schema,
                    &needed_cols,
                    &mut col_scratches,
                    &mut scratch_res,
                    &mut aggregator,
                    &mut ctx,
                    attempt_cancel.as_ref(),
                )?;
            }
        }
        drop(col_scratches);
        drop(scratch_res);
    }

    let raw_batch = if spec.distinct_spec.output_mode.is_partial() {
        aggregator.finish_partial_batch()?
    } else {
        aggregator.finish_final()?
    };

    if raw_batch.num_rows() == 0
        && spec.distinct_spec.group_col.is_none()
        && !spec.distinct_spec.output_mode.is_partial()
    {
        return emit_empty_global_distinct_batch(&spec);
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

    RecordBatch::try_new(Arc::clone(&spec.output_schema), ordered_cols)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))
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
        let is_count = if src_idx < num_distincts {
            true
        } else {
            let rider_idx = src_idx - num_distincts;
            spec.distinct_spec.riders.get(rider_idx).is_some_and(|r| {
                matches!(
                    r.kind,
                    super::merge::RiderKind::CountStar | super::merge::RiderKind::Count { .. }
                )
            })
        };
        if is_count {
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
}

impl ColTileScratch {
    /// Returns heap bytes currently allocated by this column's scratch buffers.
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
        bytes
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
    /// Generic Arrow fallback for unsupported encodings or floating-point columns.
    Arrow(ArrayRef),
}

impl PreparedDistinctCol {
    /// Decodes `tile_start..tile_start + tile_len` into a borrowed
    /// [`TileColumn`] using `scratch` with zero per-tile heap allocation.
    ///
    /// # Errors
    ///
    /// Returns a [`DataFusionError`] if Vortex tile decoding fails.
    fn decode_tile<'a>(
        &'a self,
        tile_start: usize,
        tile_len: usize,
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
                    flat: dict.flat(),
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictFlatU16 { dict, codes } => {
                let buf = scratch.u16.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFlatU16 {
                    flat: dict.flat(),
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::DictFlatU8 { dict, codes } => {
                let buf = scratch.u8.get_or_insert_with(Box::default);
                Ok(TileColumn::DictFlatU8 {
                    flat: dict.flat(),
                    codes: codes.decode_tile(range, buf).map_err(map_err)?,
                })
            }
            Self::Arrow(arr) => Ok(TileColumn::Arrow {
                array: arr.as_ref(),
                offset: tile_start,
                ancestor_mask,
            }),
        }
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

/// Unwraps any outer `vortex.shared` wrappers on `array`.
fn unwrap_shared(mut array: VortexArrayRef) -> VortexArrayRef {
    while let Some(shared) = array.as_opt::<Shared>() {
        array = shared.current_array_ref().clone();
    }
    array
}

/// Unwraps primitive-backed `vortex.ext` wrappers (`Date32`, `Date64`,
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
/// wrappers over `offset..offset + len` into `(leaf, leaf_offset, span_len)`
/// tuples without copying data.
fn peel_chunked_and_slice(
    arr: &VortexArrayRef,
    offset: usize,
    len: usize,
    out: &mut Vec<(VortexArrayRef, usize, usize)>,
) {
    if len == 0 {
        return;
    }
    if let Some(shared) = arr.as_opt::<Shared>() {
        peel_chunked_and_slice(shared.current_array_ref(), offset, len, out);
        return;
    }
    if let Some(sliced) = arr.as_opt::<Slice>() {
        let range = sliced.slice_range();
        peel_chunked_and_slice(sliced.child(), range.start + offset, len, out);
        return;
    }
    if let Some(chunked) = arr.as_opt::<Chunked>() {
        let mut remaining = len;
        let mut skip = offset;
        for chunk in chunked.iter_chunks() {
            let clen = chunk.len();
            if skip >= clen {
                skip -= clen;
                continue;
            }
            let take = remaining.min(clen - skip);
            peel_chunked_and_slice(chunk, skip, take, out);
            skip = 0;
            remaining -= take;
            if remaining == 0 {
                break;
            }
        }
        return;
    }
    out.push((arr.clone(), offset, len));
}

/// Slices a [`Validity`] to `start..start + len` without allocating for
/// `NonNullable`, `AllValid`, or `AllInvalid`.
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

/// Prepares one column span from `struct_arr` using [`PreparedPrimitive`] for
/// integer/temporal columns, [`extract_retained_flat_dict`] +
/// [`PreparedPrimitive`] codes for dictionary-encoded string/binary columns,
/// and generic Arrow fallback only for unsupported encodings.
fn prepare_column_span(
    field_arr: &VortexArrayRef,
    base_off: usize,
    base_len: usize,
    ancestor: &Validity,
    target_field: &arrow::datatypes::Field,
    ctx: &mut ExecutionCtx,
) -> DataFusionResult<PreparedDistinctCol> {
    let mut peeled = Vec::new();
    peel_chunked_and_slice(field_arr, base_off, base_len, &mut peeled);

    if peeled.len() == 1 {
        let (leaf, leaf_off, leaf_len) = peeled.pop().expect("len checked to be 1");
        let unwrapped = unwrap_shared(leaf);
        let ancestors = std::slice::from_ref(ancestor);

        // 1. Dictionary-encoded string/binary column via Journey 3 retained
        //    FlatDict + Journey 2 prepared code tiles.
        if let Some(dict) = unwrapped.as_opt::<Dict>() {
            let values = unwrap_shared(dict.values().clone());
            if let Some(retained) = extract_retained_flat_dict(&values) {
                let codes_raw = unwrap_shared(dict.codes().clone());
                let codes_span = if leaf_off == 0 && leaf_len == codes_raw.len() {
                    codes_raw
                } else {
                    codes_raw
                        .slice(leaf_off..leaf_off + leaf_len)
                        .map_err(|e| DataFusionError::External(Box::new(e)))?
                };
                if let DType::Primitive(ptype, _) = codes_span.dtype() {
                    match ptype {
                        PType::U32 => {
                            if let Some(codes) = PreparedPrimitive::<u32>::try_new(
                                codes_span.clone(),
                                ancestors,
                                ctx,
                            )
                            .map_err(|e| DataFusionError::External(Box::new(e)))?
                            {
                                return Ok(PreparedDistinctCol::DictFlatU32 {
                                    dict: retained,
                                    codes,
                                });
                            }
                        }
                        PType::U16 => {
                            if let Some(codes) = PreparedPrimitive::<u16>::try_new(
                                codes_span.clone(),
                                ancestors,
                                ctx,
                            )
                            .map_err(|e| DataFusionError::External(Box::new(e)))?
                            {
                                return Ok(PreparedDistinctCol::DictFlatU16 {
                                    dict: retained,
                                    codes,
                                });
                            }
                        }
                        PType::U8 => {
                            if let Some(codes) =
                                PreparedPrimitive::<u8>::try_new(codes_span.clone(), ancestors, ctx)
                                    .map_err(|e| DataFusionError::External(Box::new(e)))?
                            {
                                return Ok(PreparedDistinctCol::DictFlatU8 {
                                    dict: retained,
                                    codes,
                                });
                            }
                        }
                        _ => {}
                    }
                }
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
            let map_err = |e: vortex::error::VortexError| DataFusionError::External(Box::new(e));
            match ptype {
                PType::I8 => {
                    if let Some(p) =
                        PreparedPrimitive::<i8>::try_new(prim_span.clone(), ancestors, ctx)
                            .map_err(map_err)?
                    {
                        return Ok(PreparedDistinctCol::I8(p));
                    }
                }
                PType::I16 => {
                    if let Some(p) =
                        PreparedPrimitive::<i16>::try_new(prim_span.clone(), ancestors, ctx)
                            .map_err(map_err)?
                    {
                        return Ok(PreparedDistinctCol::I16(p));
                    }
                }
                PType::I32 => {
                    if let Some(p) =
                        PreparedPrimitive::<i32>::try_new(prim_span.clone(), ancestors, ctx)
                            .map_err(map_err)?
                    {
                        return Ok(PreparedDistinctCol::I32(p));
                    }
                }
                PType::I64 => {
                    if let Some(p) =
                        PreparedPrimitive::<i64>::try_new(prim_span.clone(), ancestors, ctx)
                            .map_err(map_err)?
                    {
                        return Ok(PreparedDistinctCol::I64(p));
                    }
                }
                PType::U8 => {
                    if let Some(p) =
                        PreparedPrimitive::<u8>::try_new(prim_span.clone(), ancestors, ctx)
                            .map_err(map_err)?
                    {
                        return Ok(PreparedDistinctCol::U8(p));
                    }
                }
                PType::U16 => {
                    if let Some(p) =
                        PreparedPrimitive::<u16>::try_new(prim_span.clone(), ancestors, ctx)
                            .map_err(map_err)?
                    {
                        return Ok(PreparedDistinctCol::U16(p));
                    }
                }
                PType::U32 => {
                    if let Some(p) =
                        PreparedPrimitive::<u32>::try_new(prim_span.clone(), ancestors, ctx)
                            .map_err(map_err)?
                    {
                        return Ok(PreparedDistinctCol::U32(p));
                    }
                }
                PType::U64 => {
                    if let Some(p) =
                        PreparedPrimitive::<u64>::try_new(prim_span.clone(), ancestors, ctx)
                            .map_err(map_err)?
                    {
                        return Ok(PreparedDistinctCol::U64(p));
                    }
                }
                _ => {}
            }
        }

        // 3. Fallback for unsupported encodings on this single leaf.
        let span_arr = if leaf_off == 0 && leaf_len == unwrapped.len() {
            unwrapped
        } else {
            unwrapped
                .slice(leaf_off..leaf_off + leaf_len)
                .map_err(|e| DataFusionError::External(Box::new(e)))?
        };
        let arrow_arr = span_arr
            .execute_arrow(Some(target_field), ctx)
            .map_err(|e| DataFusionError::External(Box::new(e)))?;
        return Ok(PreparedDistinctCol::Arrow(arrow_arr));
    }

    // Multi-chunk field fallback: slice and convert this column only.
    let sliced = if base_off == 0 && base_len == field_arr.len() {
        field_arr.clone()
    } else {
        field_arr
            .slice(base_off..base_off + base_len)
            .map_err(|e| DataFusionError::External(Box::new(e)))?
    };
    let arrow_arr = sliced
        .execute_arrow(Some(target_field), ctx)
        .map_err(|e| DataFusionError::External(Box::new(e)))?;
    Ok(PreparedDistinctCol::Arrow(arrow_arr))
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
#[expect(
    clippy::too_many_arguments,
    reason = "internal scan driver passing borrowed scratch, reservation, aggregator, and Vortex execution context"
)]
fn consume_distinct_scan_batch(
    batch: VortexScanBatch,
    raw_schema: &SchemaRef,
    needed_cols: &[usize],
    col_scratches: &mut [ColTileScratch],
    scratch_res: &mut FusedReservation,
    aggregator: &mut FusedDistinctAggregator,
    ctx: &mut ExecutionCtx,
    cancel: Option<&CancellationToken>,
) -> DataFusionResult<()> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(DataFusionError::Execution("query cancelled".to_owned()));
    }
    match batch {
        VortexScanBatch::Arrow(rb) => {
            if rb.num_rows() > 0 {
                aggregator.ingest_batch(&rb)?;
            }
            Ok(())
        }
        VortexScanBatch::Vortex(chunk) => {
            if chunk.is_empty() {
                return Ok(());
            }
            let num_raw_cols = raw_schema.fields().len();
            let mut outer_spans = Vec::new();
            peel_chunked_and_slice(&chunk, 0, chunk.len(), &mut outer_spans);

            for (leaf, base_off, base_len) in outer_spans {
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

                let mut prepared_cols = Vec::with_capacity(needed_cols.len());
                let mut any_arrow_fallback = false;
                for &col_idx in needed_cols {
                    let prep = prepare_column_span(
                        struct_arr.unmasked_field(col_idx),
                        base_off,
                        base_len,
                        &base_ancestor,
                        raw_schema.field(col_idx),
                        ctx,
                    )?;
                    if matches!(prep, PreparedDistinctCol::Arrow(_)) {
                        any_arrow_fallback = true;
                    }
                    prepared_cols.push((col_idx, prep));
                }

                let ancestor_mask: Option<Mask> = if any_arrow_fallback {
                    match &base_ancestor {
                        Validity::NonNullable | Validity::AllValid => None,
                        Validity::AllInvalid => Some(Mask::new_false(base_len)),
                        Validity::Array(_) => Some(
                            base_ancestor
                                .execute_mask(base_len, ctx)
                                .map_err(|e| DataFusionError::External(Box::new(e)))?,
                        ),
                    }
                } else {
                    None
                };

                let mut tile_start = 0usize;
                while tile_start < base_len {
                    if cancel.is_some_and(CancellationToken::is_cancelled) {
                        return Err(DataFusionError::Execution("query cancelled".to_owned()));
                    }
                    let tile_len = (base_len - tile_start).min(FL_CHUNK_SIZE);
                    let mut tile_cols: Vec<Option<TileColumn<'_>>> =
                        (0..num_raw_cols).map(|_| None).collect();
                    for ((col_idx, prep), scratch) in
                        prepared_cols.iter().zip(col_scratches.iter_mut())
                    {
                        let tc = prep.decode_tile(
                            tile_start,
                            tile_len,
                            scratch,
                            ancestor_mask.as_ref(),
                        )?;
                        tile_cols[*col_idx] = Some(tc);
                    }
                    aggregator.ingest_tile(tile_len, &tile_cols)?;
                    tile_start += tile_len;
                }

                let actual_scratch_bytes: usize = col_scratches
                    .iter()
                    .map(ColTileScratch::allocated_bytes)
                    .sum::<usize>()
                    .max(MIN_SCRATCH_RESERVATION_BYTES);
                scratch_res.sync_exact(actual_scratch_bytes)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow::array::{Array as _, Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryPool};
    use vortex::array::arrays::struct_::StructArrayExt as _;
    use vortex::array::arrays::{DictArray, PrimitiveArray, StructArray as VortexStructArray};
    use vortex::array::validity::Validity;
    use vortex::array::{IntoArray as _, VortexSessionExecute as _};
    use vortex::buffer::Buffer;
    use vortex::dtype::{DType, FieldNames, Nullability};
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
        ColTileScratch, PreparedDistinctCol, collect_needed_columns, consume_distinct_scan_batch,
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
        let p_grp = prepare_column_span(
            struct_arr.unmasked_field(0),
            0,
            n,
            &struct_validity,
            raw_schema.field(0),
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
            &mut ctx,
        )
        .expect("prepare v");
        assert!(
            matches!(p_v, PreparedDistinctCol::I32(_)),
            "i32 column must use PreparedPrimitive<i32>"
        );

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

        let mut agg = FusedDistinctAggregator::new(spec, Arc::clone(&pool), None);
        consume_distinct_scan_batch(
            VortexScanBatch::Vortex(struct_arr.into_array()),
            &raw_schema,
            &needed_cols,
            &mut col_scratches,
            &mut scratch_res,
            &mut agg,
            &mut ctx,
            None,
        )
        .expect("consume vortex scan batch");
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
}
