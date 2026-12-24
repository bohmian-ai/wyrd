//! Permanent grouped Vortex physical aggregation operator and adapter.
//!
//! [`VortexAggregateExec`] executes admitted grouped and scalar aggregations
//! directly over [`VortexSource`] using [`crate::engine`] and
//! [`crate::vortex_scan`]. Physical admission and descriptor compilation occur
//! at plan time in [`planner`]; unrepresentable shapes decline during planning
//! and retain their original DataFusion subtree.

use std::fmt::{self, Debug, Formatter};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, OnceLock};

use arrow::datatypes::{FieldRef, SchemaRef};
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::datasource::physical_plan::{FileScanConfig, FileSource};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::{EquivalenceProperties, PhysicalExpr};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricsSet};
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use tokio::sync::OnceCell;
use vortex_datafusion::VortexSource;

use crate::fused::top_k::TopKSpec;
use crate::vortex_scan::dict_eval::ComputedColSpec;

mod execution;
mod having;
pub(crate) mod ingest;
pub(crate) mod key_layout;
pub(crate) mod output;
pub(crate) mod planner;
pub(crate) mod scan_requirements;
pub(crate) mod state;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod tile_ingest;

use self::execution::{EngineAggPlan, EngineExecState, SharedEngineIngest, execute_plan};
use self::having::HavingPredicate;
use self::key_layout::KeyLayout;
use self::state::{AggKind, AggregateOutputMode};

/// Cloneable error wrapper for sharing ingest failures across output partitions
/// through [`tokio::sync::OnceCell`].
#[derive(Clone, Debug)]
pub(crate) enum IngestError {
    /// Memory pool reservation limit exceeded during ingest.
    ResourcesExhausted(String),
    /// Internal execution failure during ingest.
    Execution(String),
    /// Shared original [`DataFusionError`] preserving error chain.
    Shared(Arc<DataFusionError>),
}

impl IngestError {
    /// Converts a [`DataFusionError`] into a cloneable [`IngestError`],
    /// preserving the originating error variant and chain (such as
    /// [`DataFusionError::ResourcesExhausted`] or
    /// [`DataFusionError::External`] tenant-invariant failures).
    pub(crate) fn from_df(err: DataFusionError) -> Self {
        match err {
            DataFusionError::ResourcesExhausted(msg) => Self::ResourcesExhausted(msg),
            DataFusionError::Execution(msg) => Self::Execution(msg),
            DataFusionError::Shared(err) => Self::Shared(err),
            other => Self::Shared(Arc::new(other)),
        }
    }

    /// Converts this [`IngestError`] back into a [`DataFusionError`].
    pub(crate) fn into_df(self) -> DataFusionError {
        match self {
            Self::ResourcesExhausted(msg) => DataFusionError::ResourcesExhausted(msg),
            Self::Execution(msg) => DataFusionError::Execution(msg),
            Self::Shared(err) => DataFusionError::Shared(err),
        }
    }
}

/// Immutable physical specification of one [`VortexAggregateExec`] node.
#[derive(Clone)]
pub(crate) struct VortexAggregateSpec {
    /// Underlying file scan configuration.
    pub(crate) file_scan_config: FileScanConfig,
    /// Underlying Vortex file source.
    pub(crate) vortex_source: Arc<VortexSource>,
    /// Scan column indices projected for keys and aggregate inputs.
    pub(crate) needed_scan_cols: Vec<usize>,
    /// Computed columns materialized onto `DecodedSegment::columns[needed_scan_cols.len()..]`.
    pub(crate) computed_cols: Vec<ComputedColSpec>,
    /// Orthogonal physical key layout.
    pub(crate) layout: KeyLayout,
    /// Composable aggregate operations.
    pub(crate) aggs: Vec<AggKind>,
    /// `Single`, `Final`, or `Partial` output schema mode.
    pub(crate) output_mode: AggregateOutputMode,
    /// Pushed-down `HAVING` predicates evaluated before Top-K and key decoding.
    pub(crate) having: Vec<HavingPredicate>,
    /// Optional local Top-K specification pushed from `SortExec(fetch=K)`.
    pub(crate) top_k: Option<TopKSpec>,
    /// Number of output partitions.
    pub(crate) output_partitions: usize,
    /// Output `RecordBatch` schema.
    pub(crate) output_schema: SchemaRef,
}

impl VortexAggregateSpec {
    /// Returns whether a string `MIN` or `MAX` reads projected column
    /// `proj_col`.
    fn is_byte_extrema(&self, proj_col: usize) -> bool {
        self.aggs.iter().any(|agg| {
            matches!(
                agg,
                AggKind::MinBytes { proj_col: col, .. } | AggKind::MaxBytes { proj_col: col, .. }
                    if *col == proj_col
            )
        })
    }
}

/// Validated pure multi-string dictionary FrontLight descriptor compiled at plan time.
#[derive(Clone, Debug)]
pub(crate) struct ValidatedFrontLight {
    /// Needed-scan projection indices for the `2..=MAX_LIGHT_KEYS` pure string keys.
    pub(crate) key_scan_cols: Vec<usize>,
    /// Output fields for each string key column.
    pub(crate) key_fields: Vec<FieldRef>,
    /// For each aggregate, `None` for `COUNT(*)` or `Some(key_idx)` for `COUNT(key_i)`.
    pub(crate) agg_key_indices: Vec<Option<usize>>,
}

impl ValidatedFrontLight {
    /// Validates whether `spec` satisfies the pure multi-string FrontLight
    /// admission contract (`Final` mode, no computed columns, no HAVING,
    /// `2..=MAX_LIGHT_KEYS` unconditional string keys, no fixed keys,
    /// `COUNT(*)` / key `COUNT(col)` only, record-word budget `<= 64`).
    #[must_use]
    pub(crate) fn try_validate(spec: &VortexAggregateSpec) -> Option<Self> {
        if !spec.computed_cols.is_empty()
            || !spec.having.is_empty()
            || spec.output_mode != AggregateOutputMode::Final
            || spec.aggs.is_empty()
        {
            return None;
        }
        let KeyLayout::Composite(comp) = &spec.layout else {
            return None;
        };
        let nkeys = comp.str_cols.len();
        if !comp.fixed_schema.cols.is_empty()
            || !(2..=crate::engine::front_light::MAX_LIGHT_KEYS).contains(&nkeys)
            || comp
                .str_cols
                .iter()
                .any(|c| c.case_sel.is_some() || c.proj_col >= spec.needed_scan_cols.len())
        {
            return None;
        }
        let mut nonnull_cols = vec![false; nkeys];
        let mut agg_key_indices = Vec::with_capacity(spec.aggs.len());
        for agg in &spec.aggs {
            match agg {
                AggKind::CountStar => agg_key_indices.push(None),
                AggKind::Count { proj_col, .. } => {
                    let idx = comp.str_cols.iter().position(|c| c.proj_col == *proj_col)?;
                    nonnull_cols[idx] = true;
                    agg_key_indices.push(Some(idx));
                }
                _ => return None,
            }
        }
        let nonnull_slots = nonnull_cols.into_iter().filter(|&b| b).count();
        let total_words = (nkeys * 2 + 1) + 1 + nkeys + nonnull_slots + 1;
        if total_words > 64 {
            return None;
        }
        let key_scan_cols = comp
            .str_cols
            .iter()
            .map(|c| spec.needed_scan_cols[c.proj_col])
            .collect();
        let key_fields = comp
            .str_cols
            .iter()
            .map(|c| {
                Arc::new(arrow::datatypes::Field::new(
                    "k",
                    c.data_type.clone(),
                    c.nullable,
                ))
            })
            .collect();
        Some(Self {
            key_scan_cols,
            key_fields,
            agg_key_indices,
        })
    }
}

/// Plan-time validated native grouped execution descriptor.
///
/// [`VortexAggregateExec`] can only be constructed from an [`AdmittedAggregate`],
/// guaranteeing zero execution-time reclassification or fallback dispatch.
#[derive(Clone)]
pub(crate) enum AdmittedAggregate {
    /// Standard native record-descriptor execution via [`crate::engine`].
    Records(Arc<EngineAggPlan>),
    /// Pure multi-string dictionary FrontLight execution.
    FrontLight(ValidatedFrontLight),
}

/// Validates and compiles `spec` into an immutable [`AdmittedAggregate`] at
/// plan time; returns `None` when the physical shape must remain on DataFusion.
#[must_use]
pub(crate) fn try_admit_grouped_spec(spec: &VortexAggregateSpec) -> Option<AdmittedAggregate> {
    if let Some(fl) = ValidatedFrontLight::try_validate(spec) {
        return Some(AdmittedAggregate::FrontLight(fl));
    }
    EngineAggPlan::try_compile(spec)
        .ok()
        .map(|plan| AdmittedAggregate::Records(Arc::new(plan)))
}

/// Marks every [`ComputedColSpec`] referenced as a GROUP BY key column in
/// `spec.layout` so dictionary-lifted key evaluation enables automatic
/// low-cardinality compaction.
fn mark_group_key_computed_cols(spec: &mut VortexAggregateSpec) {
    let base = spec.needed_scan_cols.len();
    let mut mark = |proj_col: usize| {
        if let Some(comp_idx) = proj_col.checked_sub(base)
            && let Some(cc) = spec.computed_cols.get_mut(comp_idx)
        {
            cc.is_group_key = true;
        }
    };
    match &spec.layout {
        KeyLayout::Empty => {}
        KeyLayout::FixedU32(s) | KeyLayout::FixedU64(s) | KeyLayout::FixedU128(s) => {
            for col in &s.cols {
                mark(col.proj_col);
            }
        }
        KeyLayout::SingleString(s) => {
            mark(s.proj_col);
        }
        KeyLayout::FixedPlusStr(s) => {
            for col in &s.fixed_schema.cols {
                mark(col.proj_col);
            }
            mark(s.str_col.proj_col);
        }
        KeyLayout::Composite(s) => {
            for col in &s.fixed_schema.cols {
                mark(col.proj_col);
            }
            for col in &s.str_cols {
                mark(col.proj_col);
            }
        }
    }
}

/// Permanent native grouped physical aggregation operator over [`VortexSource`].
///
/// Constructed exclusively from a plan-time validated [`AdmittedAggregate`]
/// descriptor. Supports `Single`, `Final`, and `Partial` output modes with
/// fresh attempt-owned execution state per execution or cached restoration.
pub struct VortexAggregateExec {
    /// Immutable physical aggregation specification.
    pub(crate) spec: Arc<VortexAggregateSpec>,
    /// Immutable plan-time admitted execution descriptor.
    admitted: Arc<AdmittedAggregate>,
    /// DataFusion physical plan properties (output schema, partitioning, emission).
    properties: Arc<PlanProperties>,
    /// Per-partition execution metrics set.
    metrics: ExecutionPlanMetricsSet,
    /// Records cancellation/failure even before ingest publishes its cell.
    aborted: Arc<AtomicBool>,
    /// Originating execution error recorded on abort, preserved for unstarted siblings.
    abort_error: Arc<OnceLock<IngestError>>,
    /// Output partitions yet to retire in this execution.
    remaining: Arc<AtomicUsize>,
    /// Shared Phase-1 native ingest cell cleared once retired.
    engine_ingest: SharedEngineIngest,
}

impl VortexAggregateExec {
    /// Constructs a new [`VortexAggregateExec`] from an already-validated
    /// `(spec, admitted)` pair.
    #[must_use]
    pub(crate) fn new(mut spec: VortexAggregateSpec, admitted: AdmittedAggregate) -> Self {
        mark_group_key_computed_cols(&mut spec);
        let output_partitions = spec.output_partitions.max(1);
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&spec.output_schema)),
            Partitioning::UnknownPartitioning(output_partitions),
            EmissionType::Final,
            Boundedness::Bounded,
        ));
        Self {
            spec: Arc::new(VortexAggregateSpec {
                output_partitions,
                ..spec
            }),
            admitted: Arc::new(admitted),
            properties,
            metrics: ExecutionPlanMetricsSet::new(),
            aborted: Arc::new(AtomicBool::new(false)),
            abort_error: Arc::new(OnceLock::new()),
            remaining: Arc::new(AtomicUsize::new(output_partitions)),
            engine_ingest: Arc::new(OnceCell::new()),
        }
    }

    /// Returns the underlying [`FileScanConfig`] for Oracle's `OracleQueryScanStats`.
    #[inline]
    #[must_use]
    pub fn file_scan_config(&self) -> &FileScanConfig {
        &self.spec.file_scan_config
    }

    /// Returns the underlying [`VortexSource`] for physical-plan cache
    /// inspection and in-memory rebinding.
    #[inline]
    #[must_use]
    pub fn vortex_source(&self) -> &VortexSource {
        self.spec.vortex_source.as_ref()
    }

    /// Returns `true` when the operator's physical key layout is empty
    /// (single-batch scalar aggregate).
    #[inline]
    #[must_use]
    pub fn is_scalar_aggregate(&self) -> bool {
        matches!(self.spec.layout, KeyLayout::Empty)
    }

    /// Rebinds this operator for a fresh query execution with a newly bound
    /// tenant [`VortexSource`], fresh metrics, and fresh attempt-owned state,
    /// retaining the immutable compiled [`AdmittedAggregate`] descriptor.
    #[must_use]
    pub fn rebind_vortex_source(&self, bound: Arc<VortexSource>) -> Arc<Self> {
        let mut spec = (*self.spec).clone();
        spec.file_scan_config.file_source = Arc::clone(&bound) as Arc<dyn FileSource>;
        spec.vortex_source = bound;
        Arc::new(Self {
            spec: Arc::new(spec),
            admitted: Arc::clone(&self.admitted),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            aborted: Arc::new(AtomicBool::new(false)),
            abort_error: Arc::new(OnceLock::new()),
            remaining: Arc::new(AtomicUsize::new(self.spec.output_partitions)),
            engine_ingest: Arc::new(OnceCell::new()),
        })
    }

    /// Returns the immutable admitted execution descriptor for inspection in tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn admitted(&self) -> &AdmittedAggregate {
        &self.admitted
    }
}

impl Debug for VortexAggregateExec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("VortexAggregateExec")
            .field("layout", &self.spec.layout.display_name())
            .field("aggs", &self.spec.aggs.len())
            .field("mode", &self.spec.output_mode)
            .field("partitions", &self.spec.output_partitions)
            .finish_non_exhaustive()
    }
}

impl DisplayAs for VortexAggregateExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut Formatter<'_>) -> fmt::Result {
        let mode = match self.spec.output_mode {
            AggregateOutputMode::Single => "Single",
            AggregateOutputMode::Final => "Final",
            AggregateOutputMode::Partial => "Partial",
        };
        let route = match self.admitted.as_ref() {
            AdmittedAggregate::Records(_) => "records",
            AdmittedAggregate::FrontLight(_) => "front_light",
        };
        write!(
            f,
            "VortexAggregateExec: layout={}, route={route}, aggs={}, mode={mode}, partitions={}",
            self.spec.layout.display_name(),
            self.spec.aggs.len(),
            self.spec.output_partitions,
        )?;
        if let Some(tk) = &self.spec.top_k {
            write!(f, ", top_k={}", tk.limit)?;
        }
        Ok(())
    }
}

impl ExecutionPlan for VortexAggregateExec {
    fn name(&self) -> &'static str {
        "VortexAggregateExec"
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        Vec::new()
    }

    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        if children.is_empty() {
            Ok(self)
        } else {
            Err(DataFusionError::Plan(
                "VortexAggregateExec is a fused leaf and takes no children".to_owned(),
            ))
        }
    }

    fn reset_state(self: Arc<Self>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Ok(Arc::new(Self {
            spec: Arc::clone(&self.spec),
            admitted: Arc::clone(&self.admitted),
            properties: Arc::clone(&self.properties),
            metrics: ExecutionPlanMetricsSet::new(),
            aborted: Arc::new(AtomicBool::new(false)),
            abort_error: Arc::new(OnceLock::new()),
            remaining: Arc::new(AtomicUsize::new(self.spec.output_partitions)),
            engine_ingest: Arc::new(OnceCell::new()),
        }))
    }

    fn metrics(&self) -> Option<MetricsSet> {
        Some(self.metrics.clone_inner())
    }

    /// Streams one output partition through the plan-time admitted native
    /// execution path with zero runtime reclassification or fallback.
    ///
    /// # Errors
    ///
    /// Rejects invalid partition indices. Ingest and reduction failures surface
    /// on the stream.
    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        if partition >= self.spec.output_partitions {
            return Err(DataFusionError::Execution(format!(
                "VortexAggregateExec partition {partition} out of range ({})",
                self.spec.output_partitions
            )));
        }
        Ok(execute_plan(
            EngineExecState {
                spec: Arc::clone(&self.spec),
                admitted: Arc::clone(&self.admitted),
                ingest_cell: Arc::clone(&self.engine_ingest),
                metrics: self.metrics.clone(),
                aborted: Arc::clone(&self.aborted),
                abort_error: Arc::clone(&self.abort_error),
                remaining: Arc::clone(&self.remaining),
            },
            partition,
            context,
        ))
    }
}
