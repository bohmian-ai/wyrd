//! The four public verification sources, answered from the two private tables.
//!
//! `execution_inputs`, `execution_events`, `execution_outputs` and `results`
//! keep their registered names, schemas and grants. Their rows are derived
//! from the published lifecycle versions in `executions` and, for all but
//! `results`, the one history the terminal version selects. Nothing else in
//! `execution_history` can reach a caller: a sibling, an incomplete or a
//! losing revision yields no row, and an execution whose published records
//! contradict each other yields none at all.
//!
//! | Source | An execution has rows once |
//! |---|---|
//! | `execution_inputs` | a version publishes its activated input |
//! | `execution_events` | its terminal version is published |
//! | `execution_outputs` | that version is a winner |
//! | `results` | that version is a winner |
//!
//! A direct execution publishes one terminal version with its records, so
//! its rows follow delivery. The provider sits below the reader's row
//! filter, so rows are restricted before any caller expression sees them.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{Array as _, ArrayRef, AsArray as _, RecordBatch, UInt32Array, new_null_array};
use arrow::compute::{cast, concat_batches, take};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::error::ArrowError;
use async_trait::async_trait;
use datafusion::catalog::{Session, TableProvider};
use datafusion::common::DFSchema;
use datafusion::common::tree_node::{TreeNode as _, TreeNodeRecursion};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryReservation};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::logical_expr::utils::conjunction;
use datafusion::logical_expr::{Expr, TableProviderFilterPushDown, TableType, col, lit};
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::{
    Distribution, EquivalenceProperties, LexOrdering, OrderingRequirements, Partitioning,
    PhysicalExpr, PhysicalSortExpr,
};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use vala_verify_history::{
    Disposition, FRAME_BYTES, HeldFrame, History, HistoryError, HistoryKey, HistoryReader,
    Lifecycle, Pointer, Source as Activated, latest,
};
use wyrd_queue::variant::EncodedVariant;
use wyrd_runtime::PrincipalKind;
use wyrd_runtime::resources::ByteLedger;
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::ExecutionId;
use wyrd_spec::vala::managed_columns::{RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};

use super::rows::{FRAME_COLUMNS, FrameRows, LifecycleRows};
use crate::catalog::{PinnedSealedTable, TableRef};
use crate::namespaces::BifrostNamespace;
use crate::oracle::AuthorizedQueryContext;
use crate::oracle::exec::{OracleTableProvider, project_plan_by_name};
use crate::tables::staged::{Cell, StagedRow};
use crate::tables::verification::{ACTIVATION, INPUTS, OUTPUT, VALUE};
use crate::tables::{
    DomainTable, ExecutionEventsTable, ExecutionHistoryTable, ExecutionInputsTable,
    ExecutionOutputsTable, ExecutionsTable, ResultsTable, SHARED_DIMENSIONS,
};

/// Rows staged before a batch is emitted.
const BATCH_ROWS: usize = 1024;

/// Staged bytes that emit a batch early.
const BATCH_BYTES: usize = 4 << 20;

/// One published version: the history it belongs to, its record, and its row.
type Version = (HistoryKey, Lifecycle, u32);

/// The origin of an execution that never entered the queue.
const DIRECT: &str = "direct";

/// The origin of a queued caller submission.
const SUBMITTED: &str = "submitted";

/// Columns besides the shared dimensions that every version of an execution
/// repeats, so a filter on them can drop the execution before its history is
/// decoded.
const IDENTITY: [&str; 8] = [
    "execution_id",
    "verifier_card_uid",
    "binding_id",
    "group_id",
    "origin",
    SUBJECT_CARD_UID,
    WORKLOAD_CARD_UID,
    RUN_ID,
];

/// Whether `table` is one of the two private tables only SYSTEM may name.
pub(in crate::oracle) fn is_private(table: &TableRef) -> bool {
    table.namespace == BifrostNamespace::Verification
        && [ExecutionsTable::NAME, ExecutionHistoryTable::NAME].contains(&table.name.as_str())
}

/// The two private tables, the lifecycle first.
pub(in crate::oracle) fn private_tables() -> [TableRef; 2] {
    [ExecutionsTable::NAME, ExecutionHistoryTable::NAME]
        .map(|name| TableRef::new(BifrostNamespace::Verification, name))
}

/// One public source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::oracle) enum PublishedSource {
    /// The activated input.
    Inputs,
    /// Lifecycle versions and recorded progress, after the end.
    Events,
    /// A winner's detail.
    Outputs,
    /// A winner's summary.
    Results,
}

impl PublishedSource {
    /// The source registered as `table`, if it is one.
    pub(in crate::oracle) fn of(table: &TableRef) -> Option<Self> {
        if table.namespace != BifrostNamespace::Verification {
            return None;
        }
        match table.name.as_str() {
            ExecutionInputsTable::NAME => Some(Self::Inputs),
            ExecutionEventsTable::NAME => Some(Self::Events),
            ExecutionOutputsTable::NAME => Some(Self::Outputs),
            ResultsTable::NAME => Some(Self::Results),
            _ => None,
        }
    }

    /// The columns this source computes, typed as its table declares them.
    /// Every other column repeats the lifecycle's of the same name, or is
    /// null.
    fn computed(self) -> SchemaRef {
        let (declared, names): (Vec<Field>, &[&str]) = match self {
            Self::Inputs => (
                ExecutionInputsTable::arrow_fields(),
                &["queue_execution", INPUTS, ACTIVATION],
            ),
            Self::Events => (
                ExecutionEventsTable::arrow_fields(),
                &["event_id", "sequence", "event", "status", "reason", VALUE],
            ),
            Self::Outputs => (ExecutionOutputsTable::arrow_fields(), &[OUTPUT]),
            Self::Results => (ResultsTable::arrow_fields(), &["execution_status"]),
        };
        Arc::new(Schema::new(
            declared
                .into_iter()
                .filter(|field| names.contains(&field.name().as_str()))
                .collect::<Vec<_>>(),
        ))
    }

    /// The lifecycle column that column `name` of this source repeats.
    fn repeated(self, name: &str) -> &str {
        match (self, name) {
            (Self::Inputs, "recorded_at") => "admission_at",
            (Self::Events, "occurred_at") => "effective_at",
            _ => name,
        }
    }

    /// The revision of its history this source reads for an execution at
    /// `lifecycle`; `None` when that execution has no such rows.
    fn wanted(self, lifecycle: &Lifecycle) -> Option<Pointer> {
        let terminal = lifecycle.terminal.as_ref();
        match self {
            Self::Inputs => lifecycle.input.map(|digest| Pointer {
                revision: 0,
                digest,
            }),
            Self::Events => terminal?.selected,
            Self::Outputs => match terminal?.disposition {
                Disposition::Won(_) => terminal?.selected,
                Disposition::Stopped(_) => None,
            },
            Self::Results => None,
        }
    }
}

/// The two private tables one statement of a reader other than SYSTEM pinned.
pub(in crate::oracle) struct PrivateTables {
    /// The reader's tenant.
    tenant: DataTenantId,
    /// The published lifecycle versions, then the histories.
    providers: [Arc<dyn TableProvider>; 2],
}

impl PrivateTables {
    /// Those among `pinned`, unless `context` is SYSTEM's, which reads them
    /// by name; `None` when the statement pinned neither.
    pub(in crate::oracle) fn pinned(
        context: &AuthorizedQueryContext,
        pinned: &[(&PinnedSealedTable, Arc<OracleTableProvider>)],
    ) -> Option<Self> {
        if context.principal.kind == PrincipalKind::System {
            return None;
        }
        let provider = |table: TableRef| {
            pinned
                .iter()
                .find(|(cut, _)| cut.binding.table_ref == table)
                .map(|(_, provider)| Arc::clone(provider) as Arc<dyn TableProvider>)
        };
        let [executions, history] = private_tables().map(provider);
        Some(Self {
            tenant: context.data_tenant_id,
            providers: [executions?, history?],
        })
    }

    /// The provider of `source` over them, showing callers `schema`.
    pub(in crate::oracle) fn publish(
        &self,
        source: PublishedSource,
        schema: SchemaRef,
    ) -> PublishedProvider {
        let [executions, history] = self.providers.clone();
        PublishedProvider {
            source,
            tenant: self.tenant,
            schema,
            executions,
            history,
        }
    }
}

/// One inner table scan: its provider, the columns it reads, and the filters
/// it may prune with.
pub(in crate::oracle) type InnerScan = (Arc<dyn TableProvider>, Vec<String>, Vec<Expr>);

/// The provider registered under a public source's name.
#[derive(Debug)]
pub(in crate::oracle) struct PublishedProvider {
    /// The source.
    source: PublishedSource,
    /// The reader's tenant, which every history is verified against.
    tenant: DataTenantId,
    /// The registered table's schema, unchanged for callers.
    schema: SchemaRef,
    /// The published lifecycle versions.
    executions: Arc<dyn TableProvider>,
    /// The private histories.
    history: Arc<dyn TableProvider>,
}

impl PublishedProvider {
    /// The scans a read under `filters` makes, the lifecycle first.
    ///
    /// Only a filter on the execution's identity narrows them. Any other
    /// could hide one of two contradicting versions and so publish the other.
    // ponytail: a read without an execution id scans every history in the
    // table. Admission-day pruning needs a time filter both tables share.
    pub(in crate::oracle) fn inner_scans(&self, filters: &[Expr]) -> Vec<InnerScan> {
        let exact: Vec<Expr> = filters
            .iter()
            .filter(|filter| reads_only(filter, |name| name == "execution_id"))
            .cloned()
            .collect();
        let columns = |schema: SchemaRef| {
            schema
                .fields()
                .iter()
                .map(|field| field.name().clone())
                .collect()
        };
        let mut scans = vec![(
            Arc::clone(&self.executions),
            columns(self.executions.schema()),
            exact.clone(),
        )];
        if self.source != PublishedSource::Results {
            let mut filters = exact;
            if self.source == PublishedSource::Inputs {
                filters.push(col("sequence").eq(lit(0_i64)));
            }
            scans.push((
                Arc::clone(&self.history),
                FRAME_COLUMNS.map(str::to_owned).to_vec(),
                filters,
            ));
        }
        scans
    }
}

/// Whether `filter` reads at least one column, only columns `allowed`
/// accepts, and nothing that depends on the running query.
fn reads_only(filter: &Expr, allowed: impl Fn(&str) -> bool) -> bool {
    let columns = filter.column_refs();
    !columns.is_empty()
        && columns.iter().all(|column| allowed(column.name()))
        && !filter.is_volatile()
        && !filter
            .exists(|expr| {
                Ok(matches!(
                    expr,
                    Expr::ScalarSubquery(_)
                        | Expr::InSubquery(_)
                        | Expr::Exists(_)
                        | Expr::SetComparison(_)
                        | Expr::Placeholder(_)
                ))
            })
            .unwrap_or(true)
}

/// Whether `filter` decides whole executions.
fn decides_execution(filter: &Expr) -> bool {
    reads_only(filter, |name| {
        IDENTITY.contains(&name) || SHARED_DIMENSIONS.contains(&name)
    })
}

#[async_trait]
impl TableProvider for PublishedProvider {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::View
    }

    /// Takes filters on an execution's identity and dimensions, which are
    /// evaluated again above.
    ///
    /// # Errors
    /// Never returns an error; the signature is the trait's.
    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DataFusionResult<Vec<TableProviderFilterPushDown>> {
        Ok(filters
            .iter()
            .map(|filter| {
                if decides_execution(filter) {
                    TableProviderFilterPushDown::Inexact
                } else {
                    TableProviderFilterPushDown::Unsupported
                }
            })
            .collect())
    }

    /// # Errors
    /// Returns the planning error of either inner scan, or of a filter that
    /// does not resolve against the lifecycle.
    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        _limit: Option<usize>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let mut inputs = Vec::with_capacity(2);
        for (provider, columns, filters) in self.inner_scans(filters) {
            let schema = provider.schema();
            let indices = columns
                .iter()
                .map(|name| schema.index_of(name))
                .collect::<Result<Vec<_>, _>>()?;
            let offered: Vec<&Expr> = filters.iter().collect();
            let taken = provider.supports_filters_pushdown(&offered)?;
            let pushed: Vec<Expr> = filters
                .into_iter()
                .zip(taken)
                .filter(|(_, taken)| *taken != TableProviderFilterPushDown::Unsupported)
                .map(|(filter, _)| filter)
                .collect();
            inputs.push(provider.scan(state, Some(&indices), &pushed, None).await?);
        }
        let decisive = filters
            .iter()
            .filter(|filter| decides_execution(filter))
            .cloned();
        let keep = conjunction(decisive)
            .map(|filter| {
                let schema = DFSchema::try_from(self.executions.schema())?;
                state.create_physical_expr(filter, &schema)
            })
            .transpose()?;
        let exec = PublishedExec::new(
            self.source,
            self.tenant,
            Arc::clone(&self.schema),
            keep,
            inputs,
        )?;
        let names: Vec<String> = match projection {
            Some(projection) => projection
                .iter()
                .map(|index| self.schema.field(*index).name().clone())
                .collect(),
            None => return Ok(Arc::new(exec)),
        };
        project_plan_by_name(Arc::new(exec), &names)
    }
}

/// Derives one source's rows from its inner scans.
#[derive(Debug, Clone)]
struct PublishedExec {
    /// The source.
    source: PublishedSource,
    /// The reader's tenant.
    tenant: DataTenantId,
    /// Keeps the executions it is true of, over the lifecycle's columns.
    keep: Option<Arc<dyn PhysicalExpr>>,
    /// The lifecycle versions, then the histories a source with detail reads.
    inputs: Vec<Arc<dyn ExecutionPlan>>,
    /// Ascending executions, newest revision first: what a history is read
    /// in.
    order: LexOrdering,
    /// One bounded partition of the source's schema.
    properties: Arc<PlanProperties>,
}

impl PublishedExec {
    /// `source` of `tenant` as `schema`, from `inputs`.
    ///
    /// # Errors
    /// Returns a planning error when the histories lack the columns they are
    /// read in order of.
    fn new(
        source: PublishedSource,
        tenant: DataTenantId,
        schema: SchemaRef,
        keep: Option<Arc<dyn PhysicalExpr>>,
        inputs: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Self> {
        let ordered = |position: usize, name: &str, descending: bool| {
            let options = arrow::compute::SortOptions {
                descending,
                nulls_first: true,
            };
            PhysicalSortExpr::new(Arc::new(Column::new(name, position)), options)
        };
        let columns = match inputs.get(1) {
            Some(history) => (
                history.schema().index_of("execution_id")?,
                history.schema().index_of("sequence")?,
            ),
            None => (0, 1),
        };
        let order = LexOrdering::new([
            ordered(columns.0, "execution_id", false),
            ordered(columns.1, "sequence", true),
        ])
        .ok_or_else(|| DataFusionError::Internal("a history order is empty".to_owned()))?;
        Ok(Self {
            source,
            tenant,
            keep,
            inputs,
            order,
            properties: Arc::new(PlanProperties::new(
                EquivalenceProperties::new(schema),
                Partitioning::UnknownPartitioning(1),
                EmissionType::Incremental,
                Boundedness::Bounded,
            )),
        })
    }
}

impl DisplayAs for PublishedExec {
    /// Names the source, never a filter value.
    ///
    /// # Errors
    /// Returns the formatter's error.
    fn fmt_as(
        &self,
        _display: DisplayFormatType,
        formatter: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        write!(formatter, "PublishedExec: source={:?}", self.source)
    }
}

impl ExecutionPlan for PublishedExec {
    fn name(&self) -> &'static str {
        "PublishedExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        self.inputs.iter().collect()
    }

    /// Visits the kept-execution filter.
    ///
    /// # Errors
    /// Returns the visitor's error.
    fn apply_expressions(
        &self,
        visit: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> DataFusionResult<TreeNodeRecursion>,
    ) -> DataFusionResult<TreeNodeRecursion> {
        self.keep
            .as_ref()
            .map_or(Ok(TreeNodeRecursion::Continue), visit)
    }

    fn required_input_distribution(&self) -> Vec<Distribution> {
        vec![Distribution::SinglePartition; self.inputs.len()]
    }

    fn required_input_ordering(&self) -> Vec<Option<OrderingRequirements>> {
        let mut required = vec![None; self.inputs.len()];
        if let Some(history) = required.get_mut(1) {
            *history = Some(OrderingRequirements::from(self.order.clone()));
        }
        required
    }

    /// # Errors
    /// Returns a planning error when `children` lack a history's columns.
    fn with_new_children(
        self: Arc<Self>,
        children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        Self::new(
            self.source,
            self.tenant,
            self.schema(),
            self.keep.clone(),
            children,
        )
        .map(|exec| Arc::new(exec) as Arc<dyn ExecutionPlan>)
    }

    /// # Errors
    /// Returns the error of opening either input.
    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DataFusionResult<SendableRecordBatchStream> {
        let mut inputs = self
            .inputs
            .iter()
            .map(|input| input.execute(partition, Arc::clone(&context)))
            .collect::<DataFusionResult<Vec<_>>>()?
            .into_iter();
        let mut executions = inputs
            .next()
            .ok_or_else(|| DataFusionError::Internal("a source has no lifecycle".to_owned()))?;
        let history = inputs.next();
        let schema = self.schema();
        let (source, tenant, keep) = (self.source, self.tenant, self.keep.clone());
        let output = Arc::clone(&schema);
        let memory = MemoryConsumer::new("PublishedExec").register(context.memory_pool());
        let rows = async_stream::try_stream! {
            let mut versions = Vec::new();
            while let Some(batch) = executions.next().await {
                let batch = batch?;
                memory.try_grow(batch.get_array_memory_size())?;
                versions.push(batch);
            }
            let versions = concat_batches(&executions.schema(), &versions)?;
            let mut published = Published::new(source, tenant, output, versions, memory, keep)?;
            if let Some(batch) = published.emit(true)? {
                yield batch;
            }
            if let Some(mut history) = history {
                while let Some(batch) = history.next().await {
                    let batch = batch?;
                    let frames = FrameRows::new(&batch, "input_digest")?;
                    for row in 0..batch.num_rows() {
                        published.take(&frames, row)?;
                        if let Some(batch) = published.emit(false)? {
                            yield batch;
                        }
                    }
                }
                published.end()?;
                if let Some(batch) = published.emit(true)? {
                    yield batch;
                }
            }
        };
        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, rows)))
    }
}

/// One execution whose published versions agree.
struct Execution {
    /// Its history's key.
    key: HistoryKey,
    /// Its current version.
    lifecycle: Lifecycle,
    /// The place of each distinct version, by version, the current one last.
    rows: Vec<(i64, u32)>,
}

/// The rows of one source, as they are derived.
struct Published {
    /// The source.
    source: PublishedSource,
    /// The caller-visible schema.
    schema: SchemaRef,
    /// The computed columns.
    computed: SchemaRef,
    /// Every lifecycle version read, whose columns rows repeat.
    versions: RecordBatch,
    /// The executions still to be derived from their history.
    waiting: HashMap<ExecutionId, (Pointer, Execution)>,
    /// The one whose frames are arriving.
    reading: Option<(Execution, HistoryReader)>,
    /// Derived rows not yet emitted, by the version each repeats.
    staged: Vec<(u32, StagedRow)>,
    /// What [`Self::staged`] holds.
    staged_bytes: usize,
    /// Counts what a history being read holds.
    ledger: ByteLedger,
    /// Bytes of `versions`, always held.
    base: usize,
    /// The query's memory.
    memory: MemoryReservation,
}

impl Published {
    /// Judge every version read, and stage the rows that need no history.
    ///
    /// # Errors
    /// Returns a decoding error when the lifecycle's columns are not its
    /// table's, and the evaluation error of `keep`.
    fn new(
        source: PublishedSource,
        tenant: DataTenantId,
        schema: SchemaRef,
        versions: RecordBatch,
        memory: MemoryReservation,
        keep: Option<Arc<dyn PhysicalExpr>>,
    ) -> DataFusionResult<Self> {
        let executions = Self::judged(tenant, &versions)?;
        let kept = keep
            .map(|keep| {
                keep.evaluate(&versions)?
                    .into_array(versions.num_rows())
                    .map(|kept| kept.as_boolean().clone())
            })
            .transpose()?;
        let mut published = Self {
            source,
            schema,
            computed: source.computed(),
            versions,
            waiting: HashMap::new(),
            reading: None,
            staged: Vec::new(),
            staged_bytes: 0,
            ledger: ByteLedger::new(u64::MAX),
            base: memory.size(),
            memory,
        };
        for execution in executions {
            let Some((_, current)) = execution.rows.last() else {
                continue;
            };
            let current = *current as usize;
            if kept
                .as_ref()
                .is_some_and(|kept| kept.is_null(current) || !kept.value(current))
            {
                continue;
            }
            if let Some(selected) = source.wanted(&execution.lifecycle) {
                published
                    .waiting
                    .insert(execution.key.execution, (selected, execution));
            } else {
                published.derive(&execution, None)?;
            }
        }
        Ok(published)
    }

    /// The executions of `versions` whose records agree. One whose records
    /// contradict each other, or that no writer could have stored, is logged
    /// and left out.
    ///
    /// # Errors
    /// Returns a decoding error when the columns are not the table's.
    fn judged(tenant: DataTenantId, versions: &RecordBatch) -> DataFusionResult<Vec<Execution>> {
        let rows = LifecycleRows::new(versions)?;
        let mut grouped: HashMap<ExecutionId, Option<Vec<Version>>> = HashMap::new();
        for (row, place) in (0..versions.num_rows()).zip(0_u32..) {
            let Some(execution) = rows.execution(row) else {
                tracing::warn!("a published version names no execution");
                continue;
            };
            let group = grouped.entry(execution).or_insert_with(|| Some(Vec::new()));
            match (rows.key(tenant, row), rows.lifecycle(row)) {
                (Some(key), Some(lifecycle)) => {
                    if let Some(group) = group {
                        group.push((key, lifecycle, place));
                    }
                }
                _ => *group = None,
            }
        }
        let mut judged = Vec::with_capacity(grouped.len());
        for (execution_id, group) in grouped {
            let agreed = group.and_then(|group| {
                let key = group.first()?.0;
                if group.iter().any(|(other, _, _)| *other != key) {
                    return None;
                }
                let mut rows: Vec<_> = group
                    .iter()
                    .map(|(_, lifecycle, place)| (lifecycle.version, *place))
                    .collect();
                rows.sort_unstable();
                rows.dedup_by_key(|(version, _)| *version);
                let lifecycle = latest(group.into_iter().map(|(_, lifecycle, _)| lifecycle));
                Some(Execution {
                    key,
                    lifecycle: lifecycle.ok()??,
                    rows,
                })
            });
            if let Some(execution) = agreed {
                judged.push(execution);
            } else {
                tracing::warn!(
                    %execution_id,
                    "an execution's published versions contradict each other"
                );
            }
        }
        Ok(judged)
    }

    /// Take the frame `row` stores when a waiting execution selects it.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when it does not fit.
    fn take(&mut self, frames: &FrameRows, row: usize) -> DataFusionResult<()> {
        let Some(execution) = frames.execution(row) else {
            return Ok(());
        };
        if self
            .reading
            .as_ref()
            .is_none_or(|(reading, _)| reading.key.execution != execution)
        {
            self.end()?;
            let Some((selected, waiting)) = self.waiting.remove(&execution) else {
                return Ok(());
            };
            let reader = HistoryReader::new(&self.ledger, &[(waiting.key, selected)])
                .map_err(|error| pressure(&error))?;
            self.reading = Some((waiting, reader));
        }
        let Some((reading, reader)) = &mut self.reading else {
            return Ok(());
        };
        let Some(frame) = frames.frame(reading.key, row) else {
            return Ok(());
        };
        self.memory.try_resize(
            self.base + self.staged_bytes + held(&self.ledger) + frame.bytes.len().max(FRAME_BYTES),
        )?;
        let charge = self
            .ledger
            .try_charge(frame.bytes.len() as u64)
            .map_err(|error| pressure(&error))?;
        reader.take(HeldFrame::new(frame.into_owned(), charge));
        Ok(())
    }

    /// Derive the execution being read, now that its frames all arrived. One
    /// whose selected history is absent, incomplete or corrupt has no rows.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when its history does
    /// not fit, and the encoding error of a row.
    fn end(&mut self) -> DataFusionResult<()> {
        let Some((execution, reader)) = self.reading.take() else {
            return Ok(());
        };
        let Some((_, history)) = reader.finish().next() else {
            return Ok(());
        };
        match history {
            Ok(history) => {
                // ponytail: the pool learns of a decode after it, at most one
                // history's; charge a footprint first if pools get that small.
                self.memory
                    .try_resize(self.base + self.staged_bytes + held(&self.ledger))?;
                self.derive(&execution, Some(history))
            }
            Err(HistoryError::Pressure(refusal)) => Err(pressure(&refusal)),
            Err(error) => {
                tracing::warn!(
                    execution_id = %execution.key.execution,
                    %error,
                    "a published execution's selected history cannot be used"
                );
                Ok(())
            }
        }
    }

    /// Stage the rows of `execution`, from the `history` its source selects.
    ///
    /// # Errors
    /// Returns the encoding error of a value.
    fn derive(&mut self, execution: &Execution, history: Option<History>) -> DataFusionResult<()> {
        let Some(&(_, current)) = execution.rows.last() else {
            return Ok(());
        };
        let won = execution
            .lifecycle
            .terminal
            .as_ref()
            .and_then(|end| match &end.disposition {
                Disposition::Won(won) => Some(won.result_id),
                Disposition::Stopped(_) => None,
            });
        let selected = history
            .as_ref()
            .and_then(|history| history.state.terminal.as_ref())
            .map(|end| end.result_id);
        let reads_end = matches!(
            self.source,
            PublishedSource::Events | PublishedSource::Outputs
        );
        if reads_end && won.is_some() && won != selected {
            tracing::warn!(
                execution_id = %execution.key.execution,
                "the published result is not the one its history holds"
            );
            return Ok(());
        }
        match (self.source, history) {
            (PublishedSource::Results, _) if won.is_some() => {
                let status = <&'static str>::from(execution.lifecycle.status);
                self.stage(current, vec![Cell::text(Some(status))])
            }
            (PublishedSource::Inputs, Some(history)) => self.input(current, history),
            (PublishedSource::Outputs, Some(history)) => match history.state.terminal {
                Some(end) => {
                    let mut output = serde_json::to_value(end.outcome).map_err(external)?;
                    if let Value::Object(output) = &mut output {
                        output.remove("verdict");
                    }
                    self.stage(current, vec![variant(Some(&output))?])
                }
                None => Ok(()),
            },
            (PublishedSource::Events, history) if execution.lifecycle.terminal.is_some() => {
                self.events(execution, history, won.is_some())
            }
            _ => Ok(()),
        }
    }

    /// Stage the activated input `history` admitted, beside version `row`.
    ///
    /// # Errors
    /// Returns the encoding error of a value.
    fn input(&mut self, row: u32, history: History) -> DataFusionResult<()> {
        let origin = self
            .versions
            .column_by_name("origin")
            .map(|origin| cast(origin, &DataType::Utf8))
            .transpose()?;
        let origin = origin
            .as_ref()
            .map_or("", |origin| origin.as_string::<i32>().value(row as usize));
        let admission = history.admission;
        let inputs = match &admission.source {
            Some(Activated::Schedule(selector)) => serde_json::to_value(selector),
            Some(Activated::PullRequest(pins)) => serde_json::to_value(pins),
            None => serde_json::to_value(&admission.inputs),
        }
        .map_err(external)?;
        let activation =
            (origin == SUBMITTED).then(|| json!({ "route_overrides": admission.routes }));
        let queued = Cell::Flag(origin != DIRECT);
        self.stage(
            row,
            vec![
                queued,
                variant(Some(&inputs))?,
                variant(activation.as_ref())?,
            ],
        )
    }

    /// Stage one `status` row for each version of the ended `execution`, and
    /// one `checkpoint` of the progress its `history` selected.
    ///
    /// The outcome is left out, which only `execution_outputs` grants, and so
    /// is one a loser had recorded.
    ///
    /// # Errors
    /// Returns the encoding error of a value.
    fn events(
        &mut self,
        execution: &Execution,
        history: Option<History>,
        won: bool,
    ) -> DataFusionResult<()> {
        let id = execution.key.execution;
        let (statuses, codes) = {
            let column = |name: &str| {
                let column = self.versions.column_by_name(name);
                let column =
                    column.ok_or_else(|| ArrowError::SchemaError(format!("no {name} column")))?;
                Ok::<_, ArrowError>(cast(column, &DataType::Utf8)?.as_string::<i32>().clone())
            };
            (column("status")?, column("error_code")?)
        };
        for &(version, row) in &execution.rows {
            let place = row as usize;
            let code = codes.is_valid(place).then(|| codes.value(place));
            self.stage(
                row,
                vec![
                    Cell::text(Some(format!("{id}-v{version}"))),
                    Cell::Int(Some(version)),
                    Cell::text(Some("status")),
                    Cell::text(Some(statuses.value(place))),
                    Cell::text(code),
                    Cell::Variant(None),
                ],
            )?;
        }
        let (Some(history), Some(&(_, current))) = (history, execution.rows.last()) else {
            return Ok(());
        };
        let revision = history.chain.selected().revision;
        let mut state = history.state;
        state.failure = None;
        let ended = state.terminal.take().filter(|_| won);
        let mut value = serde_json::to_value(state).map_err(external)?;
        if let (Some(ended), Value::Object(value)) = (ended, &mut value) {
            value.insert(
                "terminal".to_owned(),
                json!({ "result_id": ended.result_id }),
            );
        }
        self.stage(
            current,
            vec![
                Cell::text(Some(format!("{id}-r{revision}"))),
                Cell::Int(Some(revision)),
                Cell::text(Some("checkpoint")),
                Cell::text(Some("terminal")),
                Cell::text(None::<&str>),
                variant(Some(&value))?,
            ],
        )
    }

    /// Stage one row repeating version `row` beside its computed `cells`.
    ///
    /// # Errors
    /// Returns [`ArrowError`] when a cell does not fit its column.
    fn stage(&mut self, row: u32, cells: Vec<Cell>) -> DataFusionResult<()> {
        let staged = StagedRow::new(Arc::clone(&self.computed), cells)?;
        self.staged_bytes += staged.owned_bytes();
        self.staged.push((row, staged));
        Ok(())
    }

    /// The staged rows as one batch, when they fill one or `all` are asked
    /// for; `None` otherwise.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when the batch does
    /// not fit, and the Arrow error of a column that does not convert.
    fn emit(&mut self, all: bool) -> DataFusionResult<Option<RecordBatch>> {
        let full = self.staged.len() >= BATCH_ROWS || self.staged_bytes >= BATCH_BYTES;
        if self.staged.is_empty() || !(all || full) {
            return Ok(None);
        }
        self.memory
            .try_resize(self.base + 2 * self.staged_bytes + held(&self.ledger))?;
        let (places, rows): (Vec<u32>, Vec<StagedRow>) =
            std::mem::take(&mut self.staged).into_iter().unzip();
        self.staged_bytes = 0;
        let places = UInt32Array::from(places);
        let computed = StagedRow::project(&rows)?;
        let columns = self
            .schema
            .fields()
            .iter()
            .map(|field| {
                let name = field.name();
                let column: ArrayRef = if let Some(column) = computed.column_by_name(name) {
                    Arc::clone(column)
                } else if let Some(column) =
                    self.versions.column_by_name(self.source.repeated(name))
                {
                    take(column, &places, None)?
                } else {
                    new_null_array(field.data_type(), places.len())
                };
                if column.data_type() == field.data_type() {
                    Ok(column)
                } else {
                    cast(&column, field.data_type())
                }
            })
            .collect::<Result<Vec<_>, ArrowError>>()?;
        Ok(Some(RecordBatch::try_new(
            Arc::clone(&self.schema),
            columns,
        )?))
    }
}

/// What `ledger` counts, as the memory pool counts.
fn held(ledger: &ByteLedger) -> usize {
    usize::try_from(ledger.used()).unwrap_or(usize::MAX)
}

/// The refusal of memory a history needs.
fn pressure(error: &dyn std::fmt::Display) -> DataFusionError {
    DataFusionError::ResourcesExhausted(error.to_string())
}

/// A value that does not encode.
fn external(error: serde_json::Error) -> DataFusionError {
    DataFusionError::External(Box::new(error))
}

/// The Variant cell of `value`, or null.
///
/// # Errors
/// Returns the error of a value that does not encode.
fn variant(value: Option<&Value>) -> DataFusionResult<Cell> {
    value
        .map(EncodedVariant::from_json)
        .transpose()
        .map(Cell::Variant)
        .map_err(|error| DataFusionError::Execution(format!("{error:?}")))
}

#[cfg(test)]
mod tests;
