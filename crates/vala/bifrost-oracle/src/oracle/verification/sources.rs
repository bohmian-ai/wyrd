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
//!
//! Both tables are read in execution order and joined as they arrive, so a
//! read holds the versions and the one history of the execution it is at and
//! the rows it has yet to emit, however many executions there are. All of it
//! is charged to the query's memory pool before it is kept.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use arrow::array::{Array as _, ArrayRef, AsArray as _, BooleanArray, RecordBatch, new_null_array};
use arrow::compute::{cast, interleave};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::error::ArrowError;
use async_trait::async_trait;
use datafusion::catalog::{Session, TableProvider};
use datafusion::common::DFSchema;
use datafusion::common::tree_node::{Transformed, TreeNode as _, TreeNodeRecursion};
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
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties};
use futures_util::StreamExt as _;
use serde::Serialize;
use serde_json::Value;
use vala_verify_history::{
    Disposition, HeldFrame, History, HistoryError, HistoryKey, HistoryReader, Lifecycle, Pointer,
    Source as Activated, Submitted, latest,
};
use wyrd_queue::variant::EncodedVariant;
use wyrd_runtime::PrincipalKind;
use wyrd_runtime::resources::{ByteCharge, ByteLedger, LedgerChange};
use wyrd_spec::DataTenantId;
use wyrd_spec::card::agent::ExecutionRoute;
use wyrd_spec::ids::{EvidenceId, SlotName, VerificationResultId};
use wyrd_spec::vala::managed_columns::{
    RUN_ID, SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME, WORKLOAD_CARD_UID,
};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{InputWait, InvocationSettlement, Producer, Publication};
use wyrd_spec::verification::state::{
    ControlRecord, ExecutionIdentity, ExecutionState, RecordedApproval,
};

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
const BATCH_BYTES: u64 = 4 << 20;

/// The origin of an execution that never entered the queue.
const DIRECT: &str = "direct";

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

/// The columns every stored frame repeats from its execution's lifecycle, so
/// a filter on them drops no frame of an execution it keeps.
const FRAMED: [&str; 4] = ["execution_id", SUBJECT_KIND, SUBJECT_NAME, SUBJECT_CARD_UID];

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
    /// `lifecycle`; `None` when that execution has no such rows, as one that
    /// ended before its input was activated has no events.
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
    /// Only a filter on the execution's identity narrows the lifecycle. Any
    /// other could hide one of two contradicting versions and so publish the
    /// other. The histories also take those on what each frame repeats: a
    /// frame is used only under the parent and admission its lifecycle names.
    // ponytail: a filter on anything else reads every history of the table,
    // which holds none of its columns; storing one there would narrow it.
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
            exact,
        )];
        if self.source != PublishedSource::Results {
            let mut filters: Vec<Expr> = filters
                .iter()
                .filter(|filter| self.decides_frame(filter))
                .filter_map(|filter| self.framed(filter))
                .collect();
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

    /// Whether `filter` decides every frame of an execution alike.
    fn decides_frame(&self, filter: &Expr) -> bool {
        reads_only(filter, |name| FRAMED.contains(&name) || self.admitted(name))
    }

    /// Whether column `name` of this source is the admission instant.
    fn admitted(&self, name: &str) -> bool {
        self.source.repeated(name) == "admission_at"
    }

    /// `filter` over the columns of a stored frame; `None` when it cannot be
    /// rewritten, which only prunes less.
    fn framed(&self, filter: &Expr) -> Option<Expr> {
        filter
            .clone()
            .transform(|expr| {
                Ok(match expr {
                    Expr::Column(column) if self.admitted(&column.name) => {
                        Transformed::yes(col("admission_at"))
                    }
                    expr => Transformed::no(expr),
                })
            })
            .ok()
            .map(|rewritten| rewritten.data)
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
    /// The registered table's schema, which callers plan against.
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    /// A view: no row of it is stored as it is shown.
    fn table_type(&self) -> TableType {
        TableType::View
    }

    /// Takes filters on what decides a whole execution or its frames, which
    /// are evaluated again above.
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
                if decides_execution(filter) || self.decides_frame(filter) {
                    TableProviderFilterPushDown::Inexact
                } else {
                    TableProviderFilterPushDown::Unsupported
                }
            })
            .collect())
    }

    /// The two inner scans under a [`PublishedExec`], projected as asked.
    /// Neither the limit nor a filter it did not take narrows them.
    ///
    /// A provider prunes files with the filters it is given but leaves rows
    /// to a filter above it, so each scan gets that filter here; the
    /// optimizer then pushes it into the files and to live readers.
    ///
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
            let mut read = columns.clone();
            for column in filters.iter().flat_map(Expr::column_refs) {
                if !read.contains(&column.name) {
                    read.push(column.name.clone());
                }
            }
            let indices = read
                .iter()
                .map(|name| schema.index_of(name))
                .collect::<Result<Vec<_>, _>>()?;
            let offered: Vec<&Expr> = filters.iter().collect();
            let taken = provider.supports_filters_pushdown(&offered)?;
            let pushed: Vec<Expr> = filters
                .iter()
                .zip(taken)
                .filter(|(_, taken)| *taken != TableProviderFilterPushDown::Unsupported)
                .map(|(filter, _)| filter.clone())
                .collect();
            let mut scan = provider.scan(state, Some(&indices), &pushed, None).await?;
            if let Some(filter) = conjunction(filters) {
                let schema = DFSchema::try_from(scan.schema())?;
                let filter = state.create_physical_expr(filter, &schema)?;
                scan = Arc::new(FilterExec::try_new(filter, scan)?);
            }
            inputs.push(project_plan_by_name(scan, &columns)?);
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
    /// What each input is read in: ascending executions, and the newest
    /// revision of a history first.
    order: Vec<LexOrdering>,
    /// One bounded partition of the source's schema.
    properties: Arc<PlanProperties>,
}

impl PublishedExec {
    /// `source` of `tenant` as `schema`, from `inputs`.
    ///
    /// # Errors
    /// Returns a planning error when an input lacks the columns it is read in
    /// order of.
    fn new(
        source: PublishedSource,
        tenant: DataTenantId,
        schema: SchemaRef,
        keep: Option<Arc<dyn PhysicalExpr>>,
        inputs: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DataFusionResult<Self> {
        let order = inputs
            .iter()
            .zip([&["execution_id"][..], &["execution_id", "sequence"]])
            .map(|(input, names)| {
                let columns = names.iter().map(|name| {
                    let options = arrow::compute::SortOptions {
                        descending: *name == "sequence",
                        nulls_first: true,
                    };
                    let column = Column::new(name, input.schema().index_of(name)?);
                    Ok(PhysicalSortExpr::new(Arc::new(column), options))
                });
                let columns = columns.collect::<DataFusionResult<Vec<_>>>()?;
                LexOrdering::new(columns)
                    .ok_or_else(|| DataFusionError::Internal("an input has no order".to_owned()))
            })
            .collect::<DataFusionResult<Vec<_>>>()?;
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
    /// The operator's name in a plan.
    fn name(&self) -> &'static str {
        "PublishedExec"
    }

    /// One bounded partition in no declared order: rows come in execution
    /// order, but callers are promised none.
    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    /// The lifecycle versions, then the histories when the source reads them.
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

    /// Every row of an execution must reach the one partition that judges it.
    fn required_input_distribution(&self) -> Vec<Distribution> {
        vec![Distribution::SinglePartition; self.inputs.len()]
    }

    /// Both inputs in execution order, which lets them be joined as they
    /// arrive, and each history newest revision first, which its reader needs.
    fn required_input_ordering(&self) -> Vec<Option<OrderingRequirements>> {
        let order = self.order.iter().cloned();
        order.map(|order| Some(order.into())).collect()
    }

    /// The same source over `children`.
    ///
    /// # Errors
    /// Returns a planning error when `children` lack a column they are read
    /// in order of.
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

    /// Derives the source's rows one execution at a time.
    ///
    /// # Errors
    /// Returns the error of opening either input. The stream returns the
    /// error of reading one, and [`DataFusionError::ResourcesExhausted`] when
    /// the query's memory pool refuses what an execution needs.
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
        let executions = inputs
            .next()
            .ok_or_else(|| DataFusionError::Internal("a source has no lifecycle".to_owned()))?;
        let memory = MemoryConsumer::new("PublishedExec").register(context.memory_pool());
        let ledger = governed(memory);
        let mut histories = inputs.next().map(|stream| Histories {
            stream,
            ledger: ledger.clone(),
            current: None,
        });
        let mut lifecycles = Lifecycles {
            stream: executions,
            tenant: self.tenant,
            keep: self.keep.clone(),
            ledger: ledger.clone(),
            current: None,
        };
        let schema = self.schema();
        let mut published = Published::new(self.source, Arc::clone(&schema), ledger);
        let rows = async_stream::try_stream! {
            while let Some(execution) = lifecycles.next().await? {
                let selected = published.source.wanted(execution.lifecycle());
                let history = match (selected, &mut histories) {
                    (Some(selected), Some(histories)) => {
                        let Some(history) = histories.read(&execution, selected).await? else {
                            continue;
                        };
                        Some(history)
                    }
                    _ => None,
                };
                published.derive(&execution, history)?;
                if let Some(batch) = published.emit(false)? {
                    yield batch;
                }
            }
            if let Some(batch) = published.emit(true)? {
                yield batch;
            }
        };
        Ok(Box::pin(RecordBatchStreamAdapter::new(schema, rows)))
    }
}

/// A ledger promising only what the pool behind `memory` grants it.
fn governed(memory: MemoryReservation) -> ByteLedger {
    let size = |bytes| usize::try_from(bytes).unwrap_or(usize::MAX);
    ByteLedger::backed(move |change| {
        match change {
            LedgerChange::Reserve(bytes) => return memory.try_grow(size(bytes)).is_ok(),
            LedgerChange::Hold(bytes) => memory.grow(size(bytes)),
            LedgerChange::Return(bytes) => memory.shrink(size(bytes)),
        }
        true
    })
}

/// One batch of lifecycle rows, held as long as a row of it is needed.
struct Versions {
    /// The rows. Declared first, so they are gone before their charge.
    batch: RecordBatch,
    /// Which of them the reader's filters keep; all of them without any.
    kept: Option<BooleanArray>,
    /// What they occupy.
    charge: ByteCharge,
}

/// The row of one published version.
#[derive(Clone)]
struct Place {
    /// The batch it is in.
    versions: Arc<Versions>,
    /// Its place there.
    row: usize,
}

impl Place {
    /// Whether the reader's filters keep this row.
    fn kept(&self) -> bool {
        self.versions
            .kept
            .as_ref()
            .is_none_or(|kept| kept.is_valid(self.row) && kept.value(self.row))
    }

    /// About what this row occupies of its batch.
    fn bytes(&self) -> u64 {
        let rows = self.versions.batch.num_rows().max(1) as u64;
        self.versions.charge.bytes().div_ceil(rows)
    }
}

/// One published version as it is judged.
#[derive(PartialEq)]
struct Version {
    /// The history it belongs to.
    key: HistoryKey,
    /// The kind, name and UID of the authorization parent it retains.
    parent: [Option<String>; 3],
    /// Its record.
    lifecycle: Lifecycle,
}

/// The versions read of one execution, before they are judged.
struct Group {
    /// Each distinct version with its row.
    versions: Vec<(Version, Place)>,
    /// What they occupy, taken before they do.
    charge: ByteCharge,
}

impl Group {
    /// Keep `version`, whose text is charged, and its `place`, growing the
    /// directory of them under its charge: the old and the new allocation
    /// exist together while it moves.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when a larger directory
    /// does not fit.
    fn hold(&mut self, version: Version, place: Place) -> DataFusionResult<()> {
        let bytes = |entries: usize| (entries * size_of::<(Version, Place)>()) as u64;
        let held = self.versions.capacity();
        if self.versions.len() == held {
            let grown = (2 * held).max(1);
            self.charge
                .try_grow(bytes(grown))
                .map_err(|refusal| pressure(&refusal))?;
            self.versions.reserve_exact(grown - held);
            self.charge.shrink(bytes(held));
        }
        self.versions.push((version, place));
        Ok(())
    }
}

/// One execution whose published versions agree.
struct Execution {
    /// Its identity as stored, which both tables are ordered by.
    identity: String,
    /// Its history's key.
    key: HistoryKey,
    /// Each distinct version before the current one with its row, in order.
    earlier: Vec<(Version, Place)>,
    /// Its current version with its row.
    current: (Version, Place),
    /// What the versions occupy.
    _charge: ByteCharge,
}

impl Execution {
    /// The execution stored as `identity` that the versions of `group`
    /// publish; `None` when there are none or they contradict each other in
    /// what they record, the parent they retain or the history they name.
    /// They are moved, never copied.
    fn judged(identity: String, group: Group) -> Option<Self> {
        let Group {
            charge,
            mut versions,
        } = group;
        let (first, _) = versions.first()?;
        let key = first.key;
        let agree = versions
            .iter()
            .all(|(version, _)| version.key == key && version.parent == first.parent);
        if !agree || key.execution.to_string() != identity {
            return None;
        }
        latest(&mut versions, |(version, _)| &version.lifecycle).ok()?;
        let current = versions.pop()?;
        Some(Self {
            identity,
            key,
            earlier: versions,
            current,
            _charge: charge,
        })
    }

    /// Its current version.
    const fn lifecycle(&self) -> &Lifecycle {
        &self.current.0.lifecycle
    }
}

/// The published executions, one at a time out of ordered lifecycle rows.
struct Lifecycles {
    /// The rows, by execution.
    stream: SendableRecordBatchStream,
    /// The reader's tenant.
    tenant: DataTenantId,
    /// Keeps the executions it is true of.
    keep: Option<Arc<dyn PhysicalExpr>>,
    /// Charged for everything held.
    ledger: ByteLedger,
    /// The batch being read and the next row of it.
    current: Option<(Arc<Versions>, LifecycleRows, usize)>,
}

impl Lifecycles {
    /// Reach the next row, reading batches as they are needed, and return its
    /// execution identity; `None` after the last one.
    ///
    /// # Errors
    /// Returns the read's error, that of evaluating a filter, a decoding
    /// error, and [`DataFusionError::ResourcesExhausted`] when a batch does
    /// not fit.
    async fn peek(&mut self) -> DataFusionResult<Option<Option<&str>>> {
        while self
            .current
            .as_ref()
            .is_none_or(|(versions, _, row)| *row >= versions.batch.num_rows())
        {
            self.current = None;
            let Some(batch) = self.stream.next().await.transpose()? else {
                return Ok(None);
            };
            let charge = self
                .ledger
                .try_charge(batch.get_array_memory_size() as u64)
                .map_err(|refusal| pressure(&refusal))?;
            let rows = LifecycleRows::new(&batch)?;
            let kept = match &self.keep {
                Some(keep) => {
                    let kept = keep.evaluate(&batch)?.into_array(batch.num_rows())?;
                    Some(kept.as_boolean().clone())
                }
                None => None,
            };
            let versions = Versions {
                batch,
                kept,
                charge,
            };
            self.current = Some((Arc::new(versions), rows, 0));
        }
        let current = self.current.as_ref();
        Ok(current.map(|(_, rows, row)| rows.identity(*row)))
    }

    /// Pass over the reached row.
    fn skip(&mut self) {
        if let Some((_, _, next)) = &mut self.current {
            *next += 1;
        }
    }

    /// Take the reached row into `group`, unless it repeats one there, and
    /// return whether a writer could have stored it. What is copied out of it
    /// is charged before it is.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when it does not fit.
    fn take(&mut self, group: &mut Group) -> DataFusionResult<bool> {
        let Some((versions, rows, next)) = &mut self.current else {
            return Ok(false);
        };
        let row = *next;
        *next += 1;
        let copied = rows.copied(row) as u64;
        group
            .charge
            .try_grow(copied)
            .map_err(|refusal| pressure(&refusal))?;
        let (Some(key), Some(lifecycle)) = (rows.key(self.tenant, row), rows.lifecycle(row)) else {
            return Ok(false);
        };
        let version = Version {
            key,
            parent: rows.parent(row).map(|part| part.map(str::to_owned)),
            lifecycle,
        };
        if group.versions.iter().any(|(held, _)| *held == version) {
            drop(version);
            group.charge.shrink(copied);
            return Ok(true);
        }
        let versions = Arc::clone(versions);
        group.hold(version, Place { versions, row })?;
        Ok(true)
    }

    /// The next execution the reader's filters keep whose records agree;
    /// `None` after the last one. One whose records contradict each other, or
    /// that no writer could have stored, is logged and left out.
    ///
    /// # Errors
    /// As [`Self::peek`].
    async fn next(&mut self) -> DataFusionResult<Option<Execution>> {
        let ledger = self.ledger.clone();
        while let Some(identity) = self.peek().await? {
            let Some(identity) = identity else {
                tracing::warn!("a published version names no execution");
                self.skip();
                continue;
            };
            // The identity and the copy an execution keeps.
            let charge = ledger
                .try_charge(2 * identity.len() as u64)
                .map_err(|refusal| pressure(&refusal))?;
            let identity = identity.to_owned();
            let mut group = Some(Group {
                versions: Vec::new(),
                charge,
            });
            while self.peek().await? == Some(Some(identity.as_str())) {
                match &mut group {
                    Some(held) => {
                        if !self.take(held)? {
                            group = None;
                        }
                    }
                    None => self.skip(),
                }
            }
            let judged = group.and_then(|group| Execution::judged(identity.clone(), group));
            let Some(execution) = judged else {
                tracing::warn!(
                    execution_id = identity,
                    "an execution's published versions contradict each other"
                );
                continue;
            };
            if execution.current.1.kept() {
                return Ok(Some(execution));
            }
        }
        Ok(None)
    }
}

/// The selected histories, one at a time out of ordered frames.
struct Histories {
    /// The frames, by execution and then newest revision first.
    stream: SendableRecordBatchStream,
    /// Charged for everything held.
    ledger: ByteLedger,
    /// The batch being read, how many rows it has, the next of them, and what
    /// it occupies.
    current: Option<(FrameRows, usize, usize, ByteCharge)>,
}

impl Histories {
    /// The history of `execution` that `selected` ends, passing over every
    /// frame before it. The caller asks in ascending order. `None`, logged,
    /// when the selected history is absent, incomplete or corrupt.
    ///
    /// # Errors
    /// Returns the read's error, a decoding error, and
    /// [`DataFusionError::ResourcesExhausted`] when the history does not fit.
    async fn read(
        &mut self,
        execution: &Execution,
        selected: Pointer,
    ) -> DataFusionResult<Option<History>> {
        let mut reader = HistoryReader::new(&self.ledger, &[(execution.key, selected)])
            .map_err(|refusal| pressure(&refusal))?;
        loop {
            let Some((frames, rows, next, _)) = &mut self.current else {
                let Some(batch) = self.stream.next().await.transpose()? else {
                    break;
                };
                let charge = self
                    .ledger
                    .try_charge(batch.get_array_memory_size() as u64)
                    .map_err(|refusal| pressure(&refusal))?;
                self.current = Some((FrameRows::new(&batch)?, batch.num_rows(), 0, charge));
                continue;
            };
            if *next >= *rows {
                self.current = None;
                continue;
            }
            match frames.identity(*next).cmp(&Some(&execution.identity)) {
                Ordering::Less => {}
                Ordering::Equal => {
                    if let Some(frame) = frames.frame(execution.key, *next) {
                        let charge = self
                            .ledger
                            .try_charge(frame.bytes.len() as u64)
                            .map_err(|refusal| pressure(&refusal))?;
                        reader.take(HeldFrame::new(frame.into_owned(), charge));
                    }
                }
                Ordering::Greater => break,
            }
            *next += 1;
        }
        match reader.finish().next() {
            Some((_, Ok(history))) => Ok(Some(history)),
            Some((_, Err(HistoryError::Pressure(refusal)))) => Err(pressure(&refusal)),
            Some((_, Err(error))) => {
                tracing::warn!(
                    execution_id = execution.identity,
                    %error,
                    "a published execution's selected history cannot be used"
                );
                Ok(None)
            }
            None => Ok(None),
        }
    }
}

/// The rows of one source, as they are derived.
struct Published {
    /// The source.
    source: PublishedSource,
    /// The caller-visible schema.
    schema: SchemaRef,
    /// The computed columns.
    computed: SchemaRef,
    /// Charged for everything held.
    ledger: ByteLedger,
    /// Derived rows not yet emitted, by the version each repeats.
    staged: Vec<(Place, StagedRow)>,
    /// What [`Self::staged`] occupies.
    staging: ByteCharge,
    /// What the last batch emitted took, until its consumer asks for more.
    emitted: ByteCharge,
}

impl Published {
    /// No rows of `source` yet, to be shown as `schema`.
    fn new(source: PublishedSource, schema: SchemaRef, ledger: ByteLedger) -> Self {
        Self {
            source,
            schema,
            computed: source.computed(),
            staged: Vec::new(),
            staging: ledger.empty_charge(),
            emitted: ledger.empty_charge(),
            ledger,
        }
    }

    /// Stage the rows of `execution`, from the `history` its source selects.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when they do not fit,
    /// and the encoding error of a value.
    fn derive(&mut self, execution: &Execution, history: Option<History>) -> DataFusionResult<()> {
        let (_, current) = &execution.current;
        // A value is built and then encoded, neither larger than what the
        // history occupies decoded.
        let _copies = history
            .as_ref()
            .map(|history| self.ledger.try_charge(2 * history.memory.bytes()))
            .transpose()
            .map_err(|refusal| pressure(&refusal))?;
        let won = execution
            .lifecycle()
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
                execution_id = execution.identity,
                "the published result is not the one its history holds"
            );
            return Ok(());
        }
        match (self.source, history) {
            (PublishedSource::Results, _) if won.is_some() => {
                let status = <&'static str>::from(execution.lifecycle().status);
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
            (PublishedSource::Events, Some(history)) => {
                self.events(execution, history, won.is_some())
            }
            _ => Ok(()),
        }
    }

    /// Stage the activated input `history` admitted, beside the version at
    /// `place`.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when the row does not
    /// fit, and the encoding error of a value.
    fn input(&mut self, place: &Place, history: History) -> DataFusionResult<()> {
        let origin = place
            .versions
            .batch
            .column_by_name("origin")
            .map(|origin| cast(&origin.slice(place.row, 1), &DataType::Utf8))
            .transpose()?;
        let direct = origin.is_some_and(|origin| origin.as_string::<i32>().value(0) == DIRECT);
        let admission = history.admission;
        let inputs = match &admission.source {
            Some(Activated::Schedule(selector)) => serde_json::to_value(selector),
            Some(Activated::Group(selector)) => serde_json::to_value(selector),
            Some(Activated::PullRequest(pins)) => serde_json::to_value(pins),
            Some(Activated::Submission(_)) | None => serde_json::to_value(&admission.inputs),
        }
        .map_err(external)?;
        let activation = match &admission.source {
            Some(Activated::Submission(submitted)) => {
                let activation = Activation {
                    route_overrides: &admission.routes,
                    submitted,
                };
                Some(serde_json::to_value(activation).map_err(external)?)
            }
            _ => None,
        };
        self.stage(
            place,
            vec![
                Cell::Flag(!direct),
                variant(Some(&inputs))?,
                variant(activation.as_ref())?,
            ],
        )
    }

    /// Stage one `status` row for each version of the ended `execution`, and
    /// one `checkpoint` of the [`progress`] its `history` selected.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when a row does not
    /// fit, and the encoding error of a value.
    fn events(
        &mut self,
        execution: &Execution,
        history: History,
        won: bool,
    ) -> DataFusionResult<()> {
        let id = &execution.identity;
        for (Version { lifecycle, .. }, place) in
            execution.earlier.iter().chain([&execution.current])
        {
            let code = match lifecycle.terminal.as_ref().map(|end| &end.disposition) {
                Some(Disposition::Stopped(error)) => Some(error.code.as_str()),
                _ => None,
            };
            self.stage(
                place,
                vec![
                    Cell::text(Some(format!("{id}-v{}", lifecycle.version))),
                    Cell::Int(Some(lifecycle.version)),
                    Cell::text(Some("status")),
                    Cell::text(Some(<&'static str>::from(lifecycle.status))),
                    Cell::text(code),
                    Cell::Variant(None),
                ],
            )?;
        }
        let (_, current) = &execution.current;
        let revision = history.chain.selected().revision;
        let value = progress(history.state, won).map_err(external)?;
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

    /// Stage one row repeating the version at `place` beside its computed
    /// `cells`.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when it does not fit,
    /// and the [`ArrowError`] of a cell that does not fit its column.
    fn stage(&mut self, place: &Place, cells: Vec<Cell>) -> DataFusionResult<()> {
        let staged = StagedRow::new(Arc::clone(&self.computed), cells)?;
        // A growing directory holds its entries twice while it moves them.
        let held = staged.owned_bytes() + 2 * size_of::<(Place, StagedRow)>();
        self.staging
            .try_grow(held as u64)
            .map_err(|refusal| pressure(&refusal))?;
        self.staged.push((place.clone(), staged));
        Ok(())
    }

    /// The staged rows as one batch, when they fill one or `all` are asked
    /// for; `None` otherwise.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when the batch does
    /// not fit, and the Arrow error of a column that does not convert.
    fn emit(&mut self, all: bool) -> DataFusionResult<Option<RecordBatch>> {
        let full = self.staged.len() >= BATCH_ROWS || self.staging.bytes() >= BATCH_BYTES;
        if self.staged.is_empty() || !(all || full) {
            return Ok(None);
        }
        let repeated: u64 = self.staged.iter().map(|(place, _)| place.bytes()).sum();
        self.emitted = self.ledger.empty_charge();
        self.emitted
            .try_grow(self.staging.bytes() + repeated)
            .map_err(|refusal| pressure(&refusal))?;
        let _staging = std::mem::replace(&mut self.staging, self.ledger.empty_charge());
        let (places, rows): (Vec<Place>, Vec<StagedRow>) =
            std::mem::take(&mut self.staged).into_iter().unzip();
        let computed = StagedRow::project(&rows)?;
        let mut held: Vec<&Arc<Versions>> = Vec::new();
        let mut picked = Vec::with_capacity(places.len());
        for Place { versions, row } in &places {
            // Rows come in the order their batches did, so the last is likely.
            let at = held.iter().rposition(|held| Arc::ptr_eq(held, versions));
            let at = at.unwrap_or_else(|| {
                held.push(versions);
                held.len() - 1
            });
            picked.push((at, *row));
        }
        let columns = self
            .schema
            .fields()
            .iter()
            .map(|field| {
                let name = field.name();
                let repeated = self.source.repeated(name);
                let stored: Option<Vec<_>> = held
                    .iter()
                    .map(|held| held.batch.column_by_name(repeated).map(AsRef::as_ref))
                    .collect();
                let column: ArrayRef = if let Some(column) = computed.column_by_name(name) {
                    Arc::clone(column)
                } else if let Some(stored) = stored {
                    interleave(&stored, &picked)?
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

/// The accepted request context of a submission, its `activation` value.
#[derive(Serialize)]
struct Activation<'a> {
    /// Per-task Agent route overrides the submission carried.
    route_overrides: &'a BTreeMap<TaskId, ExecutionRoute>,
    /// Its idempotency key, request digest and accepted authority.
    #[serde(flatten)]
    submitted: &'a Submitted,
}

/// The recorded progress `execution_events` shows of an ended execution.
#[derive(Serialize)]
struct Progress {
    /// What it was accepted for.
    identity: Option<ExecutionIdentity>,
    /// Every attempt that counts.
    invocations: Vec<Invocation>,
    /// Every accepted publication.
    publications: Vec<Accepted>,
    /// Every settled speculative disposition.
    controls: Vec<ControlRecord>,
    /// The deferred inputs it was parked for.
    waiting: BTreeSet<SlotName>,
    /// The evidence each deferred input was supplied from.
    evidence: BTreeMap<SlotName, EvidenceId>,
    /// Every approval occurrence it reached.
    approvals: Vec<RecordedApproval>,
    /// The tasks still holding for deferred inputs.
    input_waits: Vec<InputWait>,
    /// The result it won with, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal: Option<Ended>,
}

/// One invocation attempt.
#[derive(Serialize)]
struct Invocation {
    /// Its place in commit order.
    sequence: i64,
    /// The step or requirement and its attempt.
    producer: Producer,
    /// What it settled as, once it did.
    settlement: Option<InvocationSettlement>,
}

/// One accepted publication without its custody.
#[derive(Serialize)]
struct Accepted {
    /// Its place in commit order.
    sequence: i64,
    /// The publication as public reads return it.
    publication: Publication,
}

/// The outcome of a winner, by name only.
#[derive(Serialize)]
struct Ended {
    /// The result.
    result_id: VerificationResultId,
}

/// The progress of `state` a reader granted `execution_events` may see.
///
/// It leaves out what is kept only to recover the execution: where a
/// publication's bytes are stored and the call that made it, frozen fanout
/// items, Agent session turns, and the counters of unfinished attempts. It
/// also leaves out the outcome, which only `execution_outputs` grants, and
/// names its result only when the execution `won`, so one a loser had
/// recorded is not mentioned.
///
/// # Errors
/// Returns the JSON error of a value that does not encode.
fn progress(state: ExecutionState, won: bool) -> Result<Value, serde_json::Error> {
    // Named in full, so a new field is shown only once someone decides so.
    let ExecutionState {
        format: _,
        identity,
        sequence: _,
        invocations,
        publications,
        controls,
        terminal,
        failure: _,
        waiting,
        evidence,
        approvals,
        input_waits,
        agent_sessions: _,
    } = state;
    serde_json::to_value(Progress {
        identity,
        invocations: invocations
            .into_iter()
            .filter(|invocation| !invocation.released)
            .map(|invocation| Invocation {
                sequence: invocation.sequence,
                producer: invocation.producer,
                settlement: invocation.settlement,
            })
            .collect(),
        publications: publications
            .into_iter()
            .map(|accepted| Accepted {
                sequence: accepted.sequence,
                publication: accepted.publication,
            })
            .collect(),
        controls: controls
            .into_iter()
            .filter(|control| matches!(control, ControlRecord::Disposition { .. }))
            .collect(),
        waiting,
        evidence,
        approvals,
        input_waits,
        terminal: terminal.filter(|_| won).map(|end| Ended {
            result_id: end.result_id,
        }),
    })
}

/// The refusal of memory an execution needs.
fn pressure(refusal: &dyn std::fmt::Display) -> DataFusionError {
    DataFusionError::ResourcesExhausted(refusal.to_string())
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
