//! [`FusedUnorderedLimitExec`]: unordered grouped `LIMIT K` physical operator
//! over [`VortexSource`].
//!
//! Locks at most `K` candidate groups as they first appear and completes every
//! locked group's exact aggregate across all contributing spans and files
//! before emitting, avoiding full-cardinality group-table materialization
//! while never returning an incomplete partial group count.
//!
//! Emits [`super::unordered_limit::UNORDERED_LIMIT_LOCKED_GROUPS_METRIC`] ONLY
//! when [`super::work_diagnostics_enabled`] is `true`.

use std::collections::HashMap;
use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use arrow::array::{ArrayRef, Int64Array, RecordBatch};
use arrow::datatypes::{DataType, SchemaRef};
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::FileScanConfig;
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::EquivalenceProperties;
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::metrics::{BaselineMetrics, ExecutionPlanMetricsSet, MetricsSet};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use futures_util::StreamExt as _;
use futures_util::stream;
use tokio_util::sync::CancellationToken;
use vortex::array::VortexSessionExecute as _;
use vortex_datafusion::VortexSource;

use super::distinct_exec::scan_batch_to_record_batch;
use super::memory::FusedReservation;
use super::two_pass_exec::{
    CompositeKeyVal, TwoPassOutputCol, emit_key_column, extract_composite_key_val,
};
use super::unordered_limit::record_unordered_limit_locked_groups;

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
        enum UnorderedLimitStreamState {
            Pending {
                spec: Arc<FusedUnorderedLimitSpec>,
                context: Arc<TaskContext>,
                metrics: ExecutionPlanMetricsSet,
                baseline: BaselineMetrics,
                partition: usize,
            },
            Emitted {
                reservation: Option<FusedReservation>,
            },
        }

        if partition != 0 {
            return Err(DataFusionError::Internal(format!(
                "FusedUnorderedLimitExec partition {partition} out of bounds for 1 partition"
            )));
        }

        let schema = Arc::clone(&self.spec.output_schema);
        let init = UnorderedLimitStreamState::Pending {
            spec: Arc::clone(&self.spec),
            context,
            metrics: self.metrics.clone(),
            baseline: BaselineMetrics::new(&self.metrics, partition),
            partition,
        };

        let out_stream = stream::unfold(init, |state| async move {
            match state {
                UnorderedLimitStreamState::Pending {
                    spec,
                    context,
                    metrics,
                    baseline,
                    partition,
                } => {
                    let _timer = baseline.elapsed_compute().timer();
                    match execute_unordered_limit(spec, context, &metrics, partition).await {
                        Ok((batch, reservation)) => {
                            baseline.record_output(batch.num_rows());
                            Some((
                                Ok(batch),
                                UnorderedLimitStreamState::Emitted { reservation },
                            ))
                        }
                        Err(err) => Some((
                            Err(err),
                            UnorderedLimitStreamState::Emitted { reservation: None },
                        )),
                    }
                }
                UnorderedLimitStreamState::Emitted { reservation } => {
                    drop(reservation);
                    None
                }
            }
        });

        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, out_stream)))
    }
}

/// Estimates Arrow output buffer bytes for `rows` before constructing output
/// arrays.
fn estimate_unordered_limit_output_bytes(
    rows: &[(Vec<CompositeKeyVal>, i64)],
    output_col_map: &[TwoPassOutputCol],
    key_heap_bytes: usize,
) -> usize {
    let n = rows.len();
    let mut total = key_heap_bytes;
    for mapping in output_col_map {
        let col_bytes = match mapping {
            TwoPassOutputCol::CountStar => n.saturating_mul(std::mem::size_of::<i64>()),
            TwoPassOutputCol::GroupCol(_) => n.saturating_mul(16),
        };
        total = total.saturating_add(col_bytes);
    }
    total
}

/// Scans all selected files, locking up to `spec.limit` groups as they first
/// appear and completing every locked group's exact count across all remaining
/// spans and files.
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
    if spec.limit == 0 {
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
    let vx_session = spec.vortex_source.vortex_session().clone();
    let mut ctx = vx_session.create_execution_ctx();

    let entry_stride = std::mem::size_of::<(Vec<CompositeKeyVal>, i64)>().saturating_add(16);
    let init_cap = spec.limit.min(1024);
    let mut reservation = FusedReservation::new("FusedUnorderedLimitExec", &pool);
    reservation.sync_exact(init_cap.saturating_mul(entry_stride))?;
    let mut locked: HashMap<Vec<CompositeKeyVal>, i64> = HashMap::with_capacity(init_cap);
    let mut key_heap_bytes: usize = 0;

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
            let Some(rb) = scan_batch_to_record_batch(scan_batch, &spec.raw_schema, &mut ctx)?
            else {
                continue;
            };
            let row_fixed_key_bytes = spec
                .group_scan_cols
                .len()
                .saturating_mul(std::mem::size_of::<CompositeKeyVal>());
            for row in 0..rb.num_rows() {
                // Pre-admit the per-row candidate key vector before allocating.
                let live_table_bytes = locked
                    .capacity()
                    .saturating_mul(entry_stride)
                    .saturating_add(key_heap_bytes);
                reservation.sync(live_table_bytes.saturating_add(row_fixed_key_bytes))?;
                let mut key = Vec::with_capacity(spec.group_scan_cols.len());
                for &(scan_col, _) in &spec.group_scan_cols {
                    key.push(extract_composite_key_val(
                        rb.column(scan_col).as_ref(),
                        row,
                    )?);
                }
                if let Some(cnt) = locked.get_mut(&key) {
                    *cnt = cnt.saturating_add(1);
                } else if locked.len() < spec.limit {
                    let extra: usize = key
                        .capacity()
                        .saturating_mul(std::mem::size_of::<CompositeKeyVal>())
                        .saturating_add(key.iter().map(CompositeKeyVal::heap_bytes).sum());
                    let next_key_heap_bytes = key_heap_bytes.saturating_add(extra);
                    let projected_cap = if locked.len() >= locked.capacity() {
                        locked.capacity().saturating_mul(2).max(16)
                    } else {
                        locked.capacity()
                    };
                    let projected_table_bytes = projected_cap
                        .saturating_mul(entry_stride)
                        .saturating_add(next_key_heap_bytes);
                    // Admit before inserting into `locked`.
                    reservation.sync(projected_table_bytes)?;
                    key_heap_bytes = next_key_heap_bytes;
                    locked.insert(key, 1);
                }
            }
        }
    }

    let locked_groups = locked.len();
    if locked_groups > 0 {
        record_unordered_limit_locked_groups(metrics, partition, locked_groups);
    }
    if locked_groups == 0 {
        return Ok((
            RecordBatch::new_empty(Arc::clone(&spec.output_schema)),
            None,
        ));
    }

    let table_bytes = locked
        .capacity()
        .saturating_mul(entry_stride)
        .saturating_add(key_heap_bytes);
    let rows: Vec<(Vec<CompositeKeyVal>, i64)> = locked.into_iter().collect();
    let est_output_bytes =
        estimate_unordered_limit_output_bytes(&rows, &spec.output_col_map, key_heap_bytes);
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
            TwoPassOutputCol::GroupCol(pos) => emit_key_column(out_dt, &rows, *pos)?,
        };
        columns.push(col);
    }

    let batch = RecordBatch::try_new(Arc::clone(&spec.output_schema), columns)
        .map_err(|e| DataFusionError::ArrowError(Box::new(e), None))?;
    drop(rows);
    reservation.sync_exact(batch.get_array_memory_size())?;
    Ok((batch, Some(reservation)))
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
    use object_store::ObjectStore;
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
}
