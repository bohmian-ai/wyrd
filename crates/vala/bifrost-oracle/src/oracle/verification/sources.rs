//! The two public verification sources answered from the two private tables.
//!
//! A reader other than SYSTEM names `executions` and `execution_history` and
//! gets these sources instead of what is stored under those names. Nothing
//! else of the stored history can reach it: a sibling, an incomplete or a
//! losing revision yields no row, and an execution whose published records
//! contradict each other yields none at all.
//!
//! | Source | Row | An execution has it once |
//! |---|---|---|
//! | `executions` | its current version | a version publishes its activated input |
//! | `execution_history` | `input` | the same, or a direct one's input is stored |
//! | `execution_history` | `progress` | its terminal version selects a revision |
//! | `execution_history` | `output` | that version is a winner |
//!
//! A direct execution selects its own history by finishing: it stores one
//! input and one outcome and has no other revision. Its history is therefore
//! shown as soon as it is stored, whether or not its version is, and what
//! only that version knows is null until then. A queued one's admission names
//! what activated it, so without a version its history stays hidden.
//!
//! A reader gets the kinds of history it is granted and no trace of another.
//! The provider sits below the reader's row filter, so rows are restricted
//! before any caller expression sees them.
//!
//! Both tables are read in execution order and joined as they arrive, so a
//! read holds the versions and the one history of the execution it is at and
//! the rows it has yet to emit, however many executions there are. All of it
//! is charged to the query's memory pool before it is kept.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use arrow::array::{
    Array as _, ArrayRef, AsArray as _, BooleanArray, RecordBatch, StringArray, UInt32Array,
    new_null_array,
};
use arrow::compute::{cast, interleave, take};
use arrow::datatypes::{Field, Schema, SchemaRef};
use arrow::error::ArrowError;
use async_trait::async_trait;
use datafusion::catalog::{Session, TableProvider};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode as _, TreeNodeRecursion};
use datafusion::common::{DFSchema, JoinType, NullEquality};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::{MemoryConsumer, MemoryReservation};
use datafusion::execution::{SendableRecordBatchStream, TaskContext};
use datafusion::logical_expr::expr::InList;
use datafusion::logical_expr::utils::conjunction;
use datafusion::logical_expr::{
    BinaryExpr, Expr, Operator, TableProviderFilterPushDown, TableType, binary_expr, col, lit,
};
use datafusion::physical_expr::expressions::{
    CaseExpr, CastExpr, Column, DynamicFilterPhysicalExpr,
};
use datafusion::physical_expr::{
    Distribution, EquivalenceProperties, LexOrdering, OrderingRequirements, Partitioning,
    PhysicalExpr, PhysicalSortExpr, split_conjunction,
};
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::filter_pushdown::{
    ChildFilterDescription, FilterDescription, FilterPushdownPhase,
};
use datafusion::physical_plan::joins::{HashJoinExec, PartitionMode};
use datafusion::physical_plan::sorts::sort_preserving_merge::SortPreservingMergeExec;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    ChildrenPropertiesMode, DisplayAs, DisplayFormatType, ExecutionPlan,
    ExecutionPlanProperties as _, PlanProperties, ReplaceChildrenOptions,
};
use datafusion_distributed::{DesiredTaskCountEvent, DesiredTaskCountEventResponse};
use futures_util::StreamExt as _;
use serde::Serialize;
use serde_json::Value;
use vala_verify_history::{
    Disposition, Frame, HeldFrame, History, HistoryError, HistoryKey, HistoryReader, Lifecycle,
    Pointer, Source as Activated, Submitted, latest,
};
use wyrd_queue::variant::EncodedVariant;
use wyrd_runtime::resources::{ByteCharge, ByteLedger, LedgerChange};
use wyrd_spec::DataTenantId;
use wyrd_spec::card::agent::ExecutionRoute;
use wyrd_spec::ids::{CardUid, EvidenceId, SlotName, VerificationResultId};
use wyrd_spec::vala::api::{BifrostTableDescription, FieldSpec};
use wyrd_spec::vala::error::BifrostError;
use wyrd_spec::vala::managed_columns::{
    RUN_ID, SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME, WORKLOAD_CARD_UID,
};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{InputWait, InvocationSettlement, Producer, Publication};
use wyrd_spec::verification::state::{
    ControlRecord, ExecutionIdentity, ExecutionState, RecordedApproval,
};
use wyrd_types::schema::field_to_spec;
use wyrd_types::variant::variant_field;

use super::rows::{FRAME_COLUMNS, FrameRows, LifecycleRows};
use super::{ExecutionAccess, HistoryKinds};
use crate::catalog::{PinnedSealedTable, TableRef};
use crate::namespaces::BifrostNamespace;
use crate::oracle::exec::{OracleTableProvider, project_plan_by_name};
use crate::tables::fields::utf8;
use crate::tables::staged::{Cell, StagedRow};
use crate::tables::{DomainTable, ExecutionHistoryTable, ExecutionsTable, SHARED_DIMENSIONS};

/// Rows staged before a batch is emitted.
const BATCH_ROWS: usize = 1024;

/// Staged bytes that emit a batch early.
const BATCH_BYTES: u64 = 4 << 20;

/// The origin of an execution that never entered the queue.
const DIRECT: &str = "direct";

/// The Variant column holding an `input` row's named input declarations.
const INPUTS: &str = "inputs";

/// The Variant column holding an `input` row's accepted request context.
const ACTIVATION: &str = "activation";

/// The Variant column holding an `output` row's detailed judgment.
const OUTPUT: &str = "output";

/// The column holding the recorded progress of a `progress` row.
const PROGRESS: &str = "progress";

/// The column naming what an `execution_history` row holds.
const KIND: &str = "kind";

/// The columns of a stored version that `executions` leaves out: what selects
/// a history, which is the storage's own.
const SELECTION: [&str; 3] = ["input_digest", "accepted_revision", "accepted_digest"];

/// The columns besides the shared dimensions that every `execution_history`
/// row repeats from its execution's version.
const REPEATED: [&str; 7] = [
    "execution_id",
    "admission_at",
    "origin",
    "verifier_card_uid",
    SUBJECT_CARD_UID,
    WORKLOAD_CARD_UID,
    RUN_ID,
];

/// The columns of a stored frame beside [`FRAME_COLUMNS`] that a direct
/// execution's rows repeat until its version is published.
const ATTRIBUTED: [&str; 3] = [SUBJECT_CARD_UID, WORKLOAD_CARD_UID, RUN_ID];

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
/// a filter on them drops no frame of an execution it keeps. The first two say
/// where an execution is stored.
const FRAMED: [&str; 5] = [
    "execution_id",
    "admission_at",
    SUBJECT_KIND,
    SUBJECT_NAME,
    SUBJECT_CARD_UID,
];

/// The columns a filter on which first finds the executions having a version
/// it is true of, so that only their versions are read.
const SOUGHT: [&str; 3] = ["binding_id", "ended_at", "result_id"];

/// Whether `table` is one of the two private tables only SYSTEM reads as they
/// are stored.
pub(in crate::oracle) fn is_private(table: &TableRef) -> bool {
    table.namespace == BifrostNamespace::Verification
        && [ExecutionsTable::NAME, ExecutionHistoryTable::NAME].contains(&table.name.as_str())
}

/// The two private tables, the lifecycle first.
pub(in crate::oracle) fn private_tables() -> [TableRef; 2] {
    [ExecutionsTable::NAME, ExecutionHistoryTable::NAME]
        .map(|name| TableRef::new(BifrostNamespace::Verification, name))
}

/// One source derived from the private tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishedSource {
    /// `executions`: the current version of each execution whose input was
    /// activated.
    Executions,
    /// `execution_history`: these kinds of rows.
    History(HistoryKinds),
}

impl PublishedSource {
    /// The columns this source computes. Every other column repeats the
    /// version's of the same name.
    fn computed(self) -> SchemaRef {
        Arc::new(Schema::new(match self {
            Self::Executions => vec![utf8("status", false)],
            Self::History(_) => vec![
                utf8(KIND, false),
                utf8("result_id", true),
                variant_field(INPUTS, true),
                variant_field(ACTIVATION, true),
                variant_field(PROGRESS, true),
                variant_field(OUTPUT, true),
            ],
        }))
    }

    /// What callers see of it, over versions stored as `stored`.
    fn schema(self, stored: &Schema) -> SchemaRef {
        let kept = |keep: &dyn Fn(&str) -> bool| {
            let fields = stored.fields().iter();
            fields
                .filter(|field| keep(field.name()))
                .map(|field| Field::clone(field))
                .collect::<Vec<_>>()
        };
        let fields = match self {
            Self::Executions => kept(&|name| !SELECTION.contains(&name)),
            Self::History(_) => {
                let repeated =
                    kept(&|name| REPEATED.contains(&name) || SHARED_DIMENSIONS.contains(&name));
                // An unpublished execution lacks what only its version knows.
                let repeated = repeated.into_iter().map(|field| field.with_nullable(true));
                let computed = self.computed();
                let computed = computed.fields().iter().map(|field| Field::clone(field));
                repeated.chain(computed).collect()
            }
        };
        Arc::new(Schema::new(fields))
    }

    /// The kinds of history it reads.
    const fn kinds(self) -> HistoryKinds {
        match self {
            Self::Executions => HistoryKinds {
                input: false,
                progress: false,
                output: false,
            },
            Self::History(kinds) => kinds,
        }
    }
}

/// `described`, the stored `table`, as SQL shows it to every reader but
/// SYSTEM: `executions` and `execution_history` get the columns their
/// published sources have, and any other table stays as it is.
///
/// # Errors
/// Returns [`BifrostError::UnsupportedType`] when a published column has no
/// wire type.
pub fn describe_published(
    table: &TableRef,
    mut described: BifrostTableDescription,
) -> Result<BifrostTableDescription, BifrostError> {
    if !is_private(table) {
        return Ok(described);
    }
    let source = if table.name == ExecutionsTable::NAME {
        PublishedSource::Executions
    } else {
        PublishedSource::History(HistoryKinds {
            input: true,
            progress: true,
            output: true,
        })
    };
    let published = source.schema(&Schema::new(ExecutionsTable::arrow_fields()));
    let stored = std::mem::take(&mut described.user_fields);
    for field in published.fields() {
        // A column stored under the same name keeps its field id.
        let kept = stored.iter().find(|kept| kept.name == *field.name());
        let mut shown = field_to_spec(field)?;
        if let Some(kept) = kept {
            shown.metadata.clone_from(&kept.metadata);
        }
        described.user_fields.push(shown);
    }
    if source != PublishedSource::Executions {
        let repeated = |field: &FieldSpec| REPEATED.contains(&field.name.as_str());
        described.envelope_fields.retain(repeated);
    }
    Ok(described)
}

impl HistoryKinds {
    /// Whether only the input is read, which revision zero alone holds.
    const fn only_input(self) -> bool {
        self.input && !self.progress && !self.output
    }

    /// The input, and then the revision `lifecycle` ends at, as far as these
    /// kinds need them; neither before the input was activated.
    fn wanted(self, lifecycle: &Lifecycle) -> [Option<Pointer>; 2] {
        let Some(digest) = lifecycle.input else {
            return [None, None];
        };
        let input = Pointer {
            revision: 0,
            digest,
        };
        let selected = lifecycle.terminal.as_ref().and_then(|end| {
            let won = matches!(end.disposition, Disposition::Won(_));
            end.selected
                .filter(|_| self.progress || (self.output && won))
        });
        [self.input.then_some(input), selected]
    }
}

/// The two private tables one statement that may not read them raw pinned.
pub(in crate::oracle) struct PrivateTables {
    /// The reader's tenant.
    tenant: DataTenantId,
    /// What the statement may read of them.
    access: ExecutionAccess,
    /// The published lifecycle versions.
    executions: Arc<dyn TableProvider>,
    /// The histories, when the statement reads them.
    history: Option<Arc<dyn TableProvider>>,
}

impl PrivateTables {
    /// Those among `pinned` that `access` of a reader of `tenant` is over;
    /// `None` when the statement pinned neither.
    pub(in crate::oracle) fn pinned(
        tenant: DataTenantId,
        access: ExecutionAccess,
        pinned: &[(&PinnedSealedTable, Arc<OracleTableProvider>)],
    ) -> Option<Self> {
        let provider = |table: TableRef| {
            pinned
                .iter()
                .find(|(cut, _)| cut.binding.table_ref == table)
                .map(|(_, provider)| Arc::clone(provider) as Arc<dyn TableProvider>)
        };
        let [executions, history] = private_tables().map(provider);
        Some(Self {
            tenant,
            access,
            executions: executions?,
            history,
        })
    }

    /// The provider answering for the private `table`; `None` when the
    /// statement does not read it.
    pub(in crate::oracle) fn publish(&self, table: &TableRef) -> Option<PublishedProvider> {
        let (source, history) = if table.name == ExecutionsTable::NAME {
            self.access
                .summary
                .then_some((PublishedSource::Executions, None))?
        } else {
            let source = PublishedSource::History(self.access.history?);
            (source, Some(Arc::clone(self.history.as_ref()?)))
        };
        Some(PublishedProvider {
            source,
            tenant: self.tenant,
            schema: source.schema(&self.executions.schema()),
            executions: Arc::clone(&self.executions),
            history,
        })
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
    /// The columns callers see.
    schema: SchemaRef,
    /// The published lifecycle versions.
    executions: Arc<dyn TableProvider>,
    /// The private histories, for the source that reads them.
    history: Option<Arc<dyn TableProvider>>,
}

impl PublishedProvider {
    /// The scans a read under `filters` makes: the lifecycle, the histories of
    /// a source that reads them, and the [`Self::sought`] executions.
    ///
    /// Only a filter on the execution's identity or its admission, which is
    /// fixed before anything of it is stored, narrows the lifecycle. Any other
    /// could hide one of two contradicting versions and so publish the other.
    /// The histories also take those on what each frame repeats: a frame is
    /// used only under the parent and admission its lifecycle names.
    // ponytail: a filter on anything else reads every history of the table,
    // which holds none of its columns; storing one there would narrow it.
    pub(in crate::oracle) fn inner_scans(&self, filters: &[Expr]) -> Vec<InnerScan> {
        let mut scans = vec![self.lifecycle(filters)];
        scans.extend(self.histories(filters));
        scans.extend(self.sought(filters));
        scans
    }

    /// The scan of every version `filters` leave.
    fn lifecycle(&self, filters: &[Expr]) -> InnerScan {
        let schema = self.executions.schema();
        let columns = schema.fields().iter().map(|field| field.name().clone());
        let exact = filters
            .iter()
            .map(|filter| self.unmasked(filter))
            .filter(|filter| reads_only(filter, |name| FRAMED[..2].contains(&name)));
        (
            Arc::clone(&self.executions),
            columns.collect(),
            exact.collect(),
        )
    }

    /// The scan of the histories `filters` leave, for a source that reads them.
    fn histories(&self, filters: &[Expr]) -> Option<InnerScan> {
        let history = self.history.as_ref()?;
        let kinds = self.asked(filters).kinds();
        let mut filters: Vec<Expr> = filters
            .iter()
            .map(|filter| self.unmasked(filter))
            .filter(decides_frame)
            .collect();
        if kinds.only_input() {
            filters.push(col("sequence").eq(lit(0_i64)));
        }
        let columns = FRAME_COLUMNS.into_iter();
        let columns = columns.chain(SHARED_DIMENSIONS).chain(ATTRIBUTED);
        Some((
            Arc::clone(history),
            columns.map(str::to_owned).collect(),
            filters,
        ))
    }

    /// The source without the kinds of rows a filter rules out, so that none
    /// is decoded to be dropped. It never gains one.
    fn asked(&self, filters: &[Expr]) -> PublishedSource {
        let PublishedSource::History(granted) = self.source else {
            return self.source;
        };
        let asked = filters.iter().fold(granted, |kinds, filter| {
            match self.asked_kind(filter).as_deref() {
                None => kinds,
                Some(kind) => HistoryKinds {
                    input: kinds.input && kind == "input",
                    progress: kinds.progress && kind == PROGRESS,
                    output: kinds.output && kind == OUTPUT,
                },
            }
        });
        PublishedSource::History(asked)
    }

    /// The one kind of rows `filter` keeps, when it names one.
    fn asked_kind(&self, filter: &Expr) -> Option<String> {
        let Expr::BinaryExpr(BinaryExpr {
            left,
            op: Operator::Eq,
            right,
        }) = self.unmasked(filter)
        else {
            return None;
        };
        let ((Expr::Column(column), Expr::Literal(value, _))
        | (Expr::Literal(value, _), Expr::Column(column))) = (left.as_ref(), right.as_ref())
        else {
            return None;
        };
        (column.name == KIND)
            .then(|| value.try_as_str().flatten().map(str::to_owned))
            .flatten()
    }

    /// The scan naming the executions some version of which passes every
    /// filter on a [`SOUGHT`] column; `None` without such a filter, and for the
    /// histories, which hold none of those columns.
    ///
    /// A row repeats one version, so an execution it leaves out has no row the
    /// filters keep. Every version of one it names is still read and judged.
    fn sought(&self, filters: &[Expr]) -> Option<InnerScan> {
        if self.source != PublishedSource::Executions {
            return None;
        }
        let seeks = |filter: &Expr| reads_only(filter, |name| SOUGHT.contains(&name));
        let mut sought = filters
            .iter()
            .map(|filter| self.unmasked(filter))
            .filter(seeks)
            .peekable();
        sought.peek()?;
        let (provider, _, located) = self.lifecycle(filters);
        Some((
            provider,
            vec!["execution_id".to_owned()],
            located.into_iter().chain(sought).collect(),
        ))
    }

    /// What `filter` implies of the stored column it compares with values,
    /// when it compares that column as a scoped reader sees it: null on every
    /// row hidden from it. Any other filter is returned as it is.
    ///
    /// The comparison is true of no null, so it can hold only where the column
    /// itself passes. Nothing but a bare column is compared below the reader's
    /// row filter, so no expression of a caller runs on a hidden row.
    fn unmasked(&self, filter: &Expr) -> Expr {
        let bare = |masked: &Expr| {
            // The cast to the column's own type is dropped once simplified.
            let (masked, kind) = match masked {
                Expr::Cast(cast) => (cast.expr.as_ref(), Some(cast.field.data_type())),
                masked => (masked, None),
            };
            let Expr::Case(case) = masked else {
                return None;
            };
            let ([(_, shown)], None, None) =
                (case.when_then_expr.as_slice(), &case.expr, &case.else_expr)
            else {
                return None;
            };
            let column = shown.try_as_col()?;
            let stored = self.schema.field_with_name(&column.name).ok()?;
            kind.is_none_or(|kind| kind == stored.data_type())
                .then(|| Expr::clone(shown))
        };
        let value = |expr: &Expr| matches!(expr, Expr::Literal(..));
        let compares = |op: &Operator| {
            matches!(
                op,
                Operator::Eq | Operator::Lt | Operator::LtEq | Operator::Gt | Operator::GtEq
            )
        };
        let implied = match filter {
            Expr::BinaryExpr(BinaryExpr { left, op, right }) if compares(op) => {
                match (bare(left), bare(right)) {
                    (Some(left), None) if value(right) => {
                        Some(binary_expr(left, *op, Expr::clone(right)))
                    }
                    (None, Some(right)) if value(left) => {
                        Some(binary_expr(Expr::clone(left), *op, right))
                    }
                    _ => None,
                }
            }
            Expr::InList(InList {
                expr,
                list,
                negated: false,
            }) if list.iter().all(value) => {
                bare(expr).map(|expr| expr.in_list(list.clone(), false))
            }
            _ => None,
        };
        implied.unwrap_or_else(|| filter.clone())
    }
}

/// Whether `filter` decides every frame of an execution alike.
fn decides_frame(filter: &Expr) -> bool {
    reads_only(filter, |name| FRAMED.contains(&name))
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
    /// The columns callers plan against.
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    /// A view: no row of it is stored as it is shown.
    fn table_type(&self) -> TableType {
        TableType::View
    }

    /// Takes filters on what decides a whole execution or its frames, or finds
    /// executions, all of which are evaluated again above.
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
                let implied = self.unmasked(filter);
                if decides_execution(filter)
                    || decides_frame(filter)
                    || self.asked_kind(filter).is_some()
                    || reads_only(&implied, |name| SOUGHT.contains(&name))
                {
                    TableProviderFilterPushDown::Inexact
                } else {
                    TableProviderFilterPushDown::Unsupported
                }
            })
            .collect())
    }

    /// The inner scans under a [`PublishedExec`], projected as asked.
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
        let read = |(provider, columns, filters): InnerScan| async move {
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
            project_plan_by_name(scan, &columns)
        };
        let mut lifecycle = read(self.lifecycle(filters)).await?;
        if let Some(sought) = self.sought(filters) {
            lifecycle = only_sought(read(sought).await?, lifecycle)?;
        }
        let mut inputs = vec![lifecycle];
        if let Some(histories) = self.histories(filters) {
            inputs.push(read(histories).await?);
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
            self.asked(filters),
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

/// The rows of `versions` whose execution `sought` names.
///
/// The join reads `sought` first and then has the scan of `versions` skip the
/// files that hold none of them. An execution ID starts with its admission, so
/// that leaves only the days they were admitted on.
///
/// # Errors
/// Returns a planning error when either lacks an execution ID.
fn only_sought(
    sought: Arc<dyn ExecutionPlan>,
    versions: Arc<dyn ExecutionPlan>,
) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
    let id = |plan: &Arc<dyn ExecutionPlan>| -> DataFusionResult<Arc<dyn PhysicalExpr>> {
        let name = "execution_id";
        Ok(Arc::new(Column::new(name, plan.schema().index_of(name)?)))
    };
    let on = vec![(id(&sought)?, id(&versions)?)];
    let join = HashJoinExec::try_new(
        sought,
        versions,
        on,
        None,
        &JoinType::RightSemi,
        None,
        PartitionMode::CollectLeft,
        NullEquality::NullEqualsNothing,
        false,
    )?;
    Ok(Arc::new(join))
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

    /// The execution identity `key` holds as a scoped reader's join sees it:
    /// null on every row hidden from it.
    ///
    /// Only the reader's own row filter is seen through. [`Self::keep`] must
    /// already demand all that the key is shown on, so the key and the stored
    /// column agree on every row this source returns.
    fn unmasked(&self, key: &Arc<dyn PhysicalExpr>) -> Option<Arc<dyn PhysicalExpr>> {
        let own = self.schema();
        let lifecycles = self.inputs.first()?.schema();
        // The cast to the column's own type is dropped once simplified.
        let (masked, kind) = match key.downcast_ref::<CastExpr>() {
            Some(cast) => (cast.expr(), Some(cast.cast_type())),
            None => (key, None),
        };
        let case = masked.downcast_ref::<CaseExpr>()?;
        let ([(visible, shown)], None, None) =
            (case.when_then_expr(), case.expr(), case.else_expr())
        else {
            return None;
        };
        let column = shown.downcast_ref::<Column>()?;
        let stored = own.fields().get(column.index())?;
        if stored.name() != "execution_id" || kind.is_some_and(|kind| kind != stored.data_type()) {
            return None;
        }
        // Both tables name an execution's identity alike.
        let visible = Arc::clone(visible).transform(|expr| {
            let Some(column) = expr.downcast_ref::<Column>() else {
                return Ok(Transformed::no(expr));
            };
            let name = own.field(column.index()).name();
            let column = Column::new(name, lifecycles.index_of(name)?);
            Ok(Transformed::yes(Arc::new(column) as Arc<dyn PhysicalExpr>))
        });
        let visible = visible.ok()?.data;
        let kept = split_conjunction(self.keep.as_ref()?);
        split_conjunction(&visible)
            .iter()
            .all(|demand| kept.contains(demand))
            .then(|| Arc::clone(shown))
    }
}

/// Physical optimizer rule that keeps each published source on the node that
/// planned its query.
///
/// The distributed planner ends a stage only below a merge or a repartition.
/// A source over one file needs neither, so a grouping above it would send the
/// source to every peer that holds a share of that file. No peer can read it,
/// and none holds all the rows of an execution it would judge. A merge directly
/// below the source ends the stage there: peers scan and sort the two stored
/// tables, and the source reads them on this node. It passes a single
/// partition through unchanged when nothing is distributed.
///
/// A join can end a stage above the source too, to broadcast or shuffle its
/// rows to the tasks of the other side. [`Self::task_count`] keeps everything
/// above a source to one task, which leaves such a stage nothing to spread
/// and makes the planner drop it. The other side would then be read on this
/// node as well, so it is merged like a [`LiveUnionBoundary`] sibling: peers
/// still read it, and the join runs here.
///
/// It follows every rule that would drop such a merge as redundant.
///
/// [`LiveUnionBoundary`]: crate::oracle::live::LiveUnionBoundary
#[derive(Debug)]
pub(in crate::oracle) struct PublishedBoundary;

impl PublishedBoundary {
    /// Whether `plan` is or holds a published source.
    ///
    /// # Errors
    /// Never fails: the visit does not.
    fn holds_source(plan: &Arc<dyn ExecutionPlan>) -> DataFusionResult<bool> {
        plan.exists(|node| Ok(node.is::<PublishedExec>()))
    }

    /// Answers the distributed planner that a published source and whatever
    /// reads one runs as a single task, and leaves any other node to it with
    /// `None`.
    ///
    /// # Errors
    /// Returns the error of searching the node's plan for a source, which
    /// fails the planning of the query.
    pub(in crate::oracle) fn task_count(
        event: DesiredTaskCountEvent<'_>,
    ) -> Option<DataFusionResult<DesiredTaskCountEventResponse>> {
        match Self::holds_source(event.plan) {
            Ok(false) => None,
            Ok(true) => Some(Ok(DesiredTaskCountEventResponse::maximum(1))),
            Err(error) => Some(Err(error)),
        }
    }

    /// `node` with each input that holds no published source merged, when
    /// another input does.
    ///
    /// An input partitioned by its values stays as it is. The repartition that
    /// placed it already ends a stage, and an operator above may rely on the
    /// placement.
    ///
    /// # Errors
    /// Returns the error of rebuilding `node` over its merged inputs.
    fn merge_siblings(
        node: Arc<dyn ExecutionPlan>,
    ) -> DataFusionResult<Transformed<Arc<dyn ExecutionPlan>>> {
        let children = node.children();
        let held = children.iter().map(|child| Self::holds_source(child));
        let held = held.collect::<DataFusionResult<Vec<_>>>()?;
        if held.iter().all(|held| *held) || !held.contains(&true) {
            return Ok(Transformed::no(node));
        }
        let merged = children.into_iter().zip(held).map(|(child, held)| {
            let placed = !matches!(
                child.output_partitioning(),
                Partitioning::RoundRobinBatch(_) | Partitioning::UnknownPartitioning(_)
            );
            let merges =
                child.is::<SortPreservingMergeExec>() || child.is::<CoalescePartitionsExec>();
            let child = Arc::clone(child);
            if held || placed || merges {
                return child;
            }
            match child.output_ordering().cloned() {
                Some(order) => Arc::new(SortPreservingMergeExec::new(order, child)),
                None => Arc::new(CoalescePartitionsExec::new(child)) as Arc<dyn ExecutionPlan>,
            }
        });
        let merged = merged.collect();
        let recompute = ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute);
        node.replace_children(merged, recompute)
            .map(Transformed::yes)
    }
}

impl PhysicalOptimizerRule for PublishedBoundary {
    /// Merges each input of every published source in the order it is read,
    /// and whatever is read beside a source.
    ///
    /// # Errors
    /// Returns the error of rebuilding an operator over its merged inputs.
    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        plan.transform_up(|node| {
            let Some(source) = node.downcast_ref::<PublishedExec>() else {
                return Self::merge_siblings(node);
            };
            let merged = source
                .inputs
                .iter()
                .zip(&source.order)
                .map(|(input, order)| {
                    if input.is::<SortPreservingMergeExec>() {
                        return Arc::clone(input);
                    }
                    Arc::new(SortPreservingMergeExec::new(
                        order.clone(),
                        Arc::clone(input),
                    ))
                });
            let merged = merged.collect();
            let recompute = ReplaceChildrenOptions::new(ChildrenPropertiesMode::Recompute);
            node.replace_children(merged, recompute)
                .map(Transformed::yes)
        })
        .map(|transformed| transformed.data)
    }

    /// Names the rule in `DataFusion` optimizer traces.
    fn name(&self) -> &'static str {
        "bifrost_published_boundary"
    }

    /// Asks `DataFusion` to verify the rewrite preserved the plan schema.
    fn schema_check(&self) -> bool {
        true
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

    /// Offers each input what a join above learns of the executions it needs,
    /// so that neither is read for the others. The histories also take a
    /// filter that reads their parent's [`FRAMED`] columns, as a scoped
    /// reader's does.
    ///
    /// The executions a join seeks are offered over the stored identity when
    /// the join compares it as a scoped reader sees it. A filter a caller
    /// wrote is offered as it is.
    ///
    /// # Errors
    /// Returns the error of rewriting a filter over an input.
    fn gather_filters_for_pushdown(
        &self,
        _phase: FilterPushdownPhase,
        parent_filters: Vec<Arc<dyn PhysicalExpr>>,
        _config: &ConfigOptions,
    ) -> DataFusionResult<FilterDescription> {
        let own = self.schema();
        let parent_filters = parent_filters
            .into_iter()
            .map(|filter| {
                if !filter.is::<DynamicFilterPhysicalExpr>() {
                    return Ok(filter);
                }
                let keys = filter.children().into_iter().map(|key| self.unmasked(key));
                match keys.collect::<Option<Vec<_>>>() {
                    Some(keys) => filter.with_new_children(keys),
                    None => Ok(filter),
                }
            })
            .collect::<DataFusionResult<Vec<_>>>()?;
        let mut description = FilterDescription::new();
        for (input, columns) in self.inputs.iter().zip([&FRAMED[..1], &FRAMED[..]]) {
            let schema = input.schema();
            let places = columns
                .iter()
                .filter_map(|name| Some((own.index_of(name).ok()?, schema.index_of(name).ok()?)))
                .collect();
            description =
                description.with_child(ChildFilterDescription::from_child_with_column_mapping(
                    &parent_filters,
                    places,
                    input,
                )?);
        }
        Ok(description)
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
            tenant: self.tenant,
            versions: self.inputs[0].schema(),
            keep: self.keep.clone(),
            kinds: self.source.kinds(),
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
            while let Some(reached) = lifecycles.next().await? {
                let Some(histories) = &mut histories else {
                    if let Some(execution) = &reached.execution {
                        published.summary(execution)?;
                    }
                    if let Some(batch) = published.emit(false)? {
                        yield batch;
                    }
                    continue;
                };
                while let Some(delivered) = histories.unpublished(Some(&reached.identity)).await? {
                    published.delivered(delivered)?;
                    if let Some(batch) = published.emit(false)? {
                        yield batch;
                    }
                }
                if let Some(execution) = &reached.execution {
                    let detail = histories.read(&reached.identity, execution).await?;
                    published.history(&reached.identity, execution, detail)?;
                }
                histories.pass(&reached.identity).await?;
                if let Some(batch) = published.emit(false)? {
                    yield batch;
                }
            }
            if let Some(histories) = &mut histories {
                while let Some(delivered) = histories.unpublished(None).await? {
                    published.delivered(delivered)?;
                    if let Some(batch) = published.emit(false)? {
                        yield batch;
                    }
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

impl Versions {
    /// The rows of `batch`, which occupy `charge`, judged by `keep`.
    ///
    /// # Errors
    /// Returns the error of evaluating the filter.
    fn new(
        batch: RecordBatch,
        keep: Option<&Arc<dyn PhysicalExpr>>,
        charge: ByteCharge,
    ) -> DataFusionResult<Self> {
        let kept = match keep {
            Some(keep) => {
                let kept = keep.evaluate(&batch)?.into_array(batch.num_rows())?;
                Some(kept.as_boolean().clone())
            }
            None => None,
        };
        Ok(Self {
            batch,
            kept,
            charge,
        })
    }
}

/// The row of one published version, or of what stands in for it.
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
    /// Its history's key.
    key: HistoryKey,
    /// Its current version.
    lifecycle: Lifecycle,
    /// The row of that version.
    place: Place,
    /// What the versions occupied.
    _charge: ByteCharge,
}

impl Execution {
    /// The execution stored as `identity` that the versions of `group`
    /// publish; `None` when there are none or they contradict each other in
    /// what they record, the parent they retain or the history they name.
    fn judged(identity: &str, group: Group) -> Option<Self> {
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
        let (Version { lifecycle, .. }, place) = versions.pop()?;
        Some(Self {
            key,
            lifecycle,
            place,
            _charge: charge,
        })
    }

    /// The result it won with, when it did.
    fn won(&self) -> Option<VerificationResultId> {
        match &self.lifecycle.terminal.as_ref()?.disposition {
            Disposition::Won(won) => Some(won.result_id),
            Disposition::Stopped(_) => None,
        }
    }
}

/// One execution identity some version was read of.
struct Reached {
    /// The identity as stored, which both tables are ordered by.
    identity: String,
    /// The execution, unless its records contradict each other or the
    /// reader's filters drop it.
    execution: Option<Execution>,
    /// What the identity occupies.
    _charge: ByteCharge,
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
            let versions = Versions::new(batch, self.keep.as_ref(), charge)?;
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

    /// The next execution identity, with the execution when its records agree
    /// and the reader's filters keep it; `None` after the last one. One whose
    /// records contradict each other, or that no writer could have stored, is
    /// logged.
    ///
    /// # Errors
    /// As [`Self::peek`].
    async fn next(&mut self) -> DataFusionResult<Option<Reached>> {
        let ledger = self.ledger.clone();
        while let Some(identity) = self.peek().await? {
            let Some(identity) = identity else {
                tracing::warn!("a published version names no execution");
                self.skip();
                continue;
            };
            let charge = ledger
                .try_charge(identity.len() as u64)
                .map_err(|refusal| pressure(&refusal))?;
            let identity = identity.to_owned();
            let mut group = Some(Group {
                versions: Vec::new(),
                charge: ledger.empty_charge(),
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
            let judged = group.and_then(|group| Execution::judged(&identity, group));
            if judged.is_none() {
                tracing::warn!(
                    execution_id = identity,
                    "an execution's published versions contradict each other"
                );
            }
            return Ok(Some(Reached {
                identity,
                execution: judged.filter(|execution| execution.place.kept()),
                _charge: charge,
            }));
        }
        Ok(None)
    }
}

/// One batch of frames being read.
struct Frames {
    /// The rows as stored. Declared first, so they are gone before their
    /// charge.
    batch: RecordBatch,
    /// The same, decoded.
    rows: FrameRows,
    /// The next of them.
    next: usize,
    /// What they occupy.
    _charge: ByteCharge,
}

/// The input of one execution, and the revision it ended at, as far as they
/// were read.
type Detail = [Option<History>; 2];

/// The records of a direct execution no version of which was read.
struct Delivered {
    /// Its identity.
    identity: String,
    /// What its rows repeat.
    place: Place,
    /// Its records.
    detail: Detail,
}

/// One revision of a direct execution, as its first frame names it.
struct Stored {
    /// Its history.
    key: HistoryKey,
    /// What its frames repeat of the execution.
    parent: RecordBatch,
    /// The revision.
    pointer: Pointer,
    /// What [`Self::parent`] occupies.
    _charge: ByteCharge,
}

impl Stored {
    /// Whether a frame of `key` repeating `parent` is of the same execution.
    fn names(&self, key: HistoryKey, parent: &RecordBatch) -> bool {
        self.key == key && self.parent == *parent
    }
}

/// The selected histories, one at a time out of ordered frames.
struct Histories {
    /// The frames, by execution and then newest revision first.
    stream: SendableRecordBatchStream,
    /// The reader's tenant.
    tenant: DataTenantId,
    /// The columns a version is read in.
    versions: SchemaRef,
    /// Keeps the executions it is true of, over those columns.
    keep: Option<Arc<dyn PhysicalExpr>>,
    /// What is read of each history.
    kinds: HistoryKinds,
    /// Charged for everything held.
    ledger: ByteLedger,
    /// The batch being read.
    current: Option<Frames>,
}

impl Histories {
    /// Reach the next frame, reading batches as they are needed; `None` after
    /// the last one.
    ///
    /// # Errors
    /// Returns the read's error, a decoding error, and
    /// [`DataFusionError::ResourcesExhausted`] when a batch does not fit.
    async fn peek(&mut self) -> DataFusionResult<Option<&mut Frames>> {
        while self
            .current
            .as_ref()
            .is_none_or(|frames| frames.next >= frames.batch.num_rows())
        {
            self.current = None;
            let Some(batch) = self.stream.next().await.transpose()? else {
                return Ok(None);
            };
            let charge = self
                .ledger
                .try_charge(batch.get_array_memory_size() as u64)
                .map_err(|refusal| pressure(&refusal))?;
            self.current = Some(Frames {
                rows: FrameRows::new(&batch)?,
                batch,
                next: 0,
                _charge: charge,
            });
        }
        Ok(self.current.as_mut())
    }

    /// Pass over every frame of `identity` that is next.
    ///
    /// # Errors
    /// As [`Self::peek`].
    async fn pass(&mut self, identity: &str) -> DataFusionResult<()> {
        while let Some(frames) = self.peek().await?
            && frames.rows.identity(frames.next) == Some(identity)
        {
            frames.next += 1;
        }
        Ok(())
    }

    /// The input of `execution`, whose frames stored as `identity` are next,
    /// and the revision it ended at, as far as they are read. Each is judged
    /// alone, so a revision that cannot be used does not hide the input.
    ///
    /// # Errors
    /// As [`Self::peek`], also when a history does not fit.
    async fn read(&mut self, identity: &str, execution: &Execution) -> DataFusionResult<Detail> {
        let ledger = self.ledger.clone();
        let mut readers = [None, None];
        for (reader, wanted) in readers
            .iter_mut()
            .zip(self.kinds.wanted(&execution.lifecycle))
        {
            if let Some(pointer) = wanted {
                *reader = Some(opened(&ledger, execution.key, pointer)?);
            }
        }
        if readers.iter().all(Option::is_none) {
            return Ok([None, None]);
        }
        while let Some(frames) = self.peek().await?
            && frames.rows.identity(frames.next) == Some(identity)
        {
            if let Some(frame) = frames.rows.frame(execution.key, frames.next) {
                offer(&ledger, &mut readers, &frame)?;
            }
            frames.next += 1;
        }
        let [input, selected] = readers;
        Ok([finished(identity, input)?, finished(identity, selected)?])
    }

    /// The next direct execution `before` an identity, or before the end, that
    /// no version was read of; the caller asks in ascending order. `None` when
    /// there is no further one.
    ///
    /// A direct execution stores one input and at most one revision after it.
    /// One whose input is contradicted, or that the queue admitted, is passed
    /// over.
    ///
    /// # Errors
    /// As [`Self::read`].
    async fn unpublished(&mut self, before: Option<&str>) -> DataFusionResult<Option<Delivered>> {
        let ledger = self.ledger.clone();
        while let Some(frames) = self.peek().await? {
            let Some(identity) = frames.rows.identity(frames.next) else {
                tracing::warn!("a stored history row names no execution");
                frames.next += 1;
                continue;
            };
            if before.is_some_and(|before| identity >= before) {
                return Ok(None);
            }
            let charge = ledger
                .try_charge(identity.len() as u64)
                .map_err(|refusal| pressure(&refusal))?;
            let identity = identity.to_owned();
            let delivered = self.delivery(&identity).await?;
            self.pass(&identity).await?;
            drop(charge);
            if delivered.is_some() {
                return Ok(delivered);
            }
        }
        Ok(None)
    }

    /// The records of `identity`, whose frames are next, when they are those
    /// of one direct execution the reader's filters keep. What contradicts its
    /// outcome hides that alone, so its input is shown whatever else was read.
    ///
    /// # Errors
    /// As [`Self::read`].
    async fn delivery(&mut self, identity: &str) -> DataFusionResult<Option<Delivered>> {
        let (ledger, tenant) = (self.ledger.clone(), self.tenant);
        let read = [self.kinds.input, self.kinds.progress || self.kinds.output];
        // The input, then the revision after it.
        let mut stored: [Option<Stored>; 2] = [None, None];
        let mut sound = [true; 2];
        let mut readers = [None, None];
        while let Some(frames) = self.peek().await?
            && frames.rows.identity(frames.next) == Some(identity)
        {
            let row = frames.next;
            frames.next += 1;
            let Some(revision) = frames.rows.revision(row) else {
                continue;
            };
            let place = usize::from(revision != 0);
            let key = frames.rows.key(tenant, row).filter(|_| revision <= 1);
            let frame = key.and_then(|key| Some((key, frames.rows.frame(key, row)?)));
            let Some((key, frame)) = frame else {
                sound[place] = false;
                continue;
            };
            let parent = attribution(&frames.batch, row)?;
            let pointer = frame.header.pointer;
            if let Some(held) = &stored[place] {
                sound[place] &= held.names(key, &parent) && held.pointer == pointer;
            } else {
                let charge = ledger
                    .try_charge(parent.get_array_memory_size() as u64)
                    .map_err(|refusal| pressure(&refusal))?;
                if read[place] {
                    readers[place] = Some(opened(&ledger, key, pointer)?);
                }
                stored[place] = Some(Stored {
                    key,
                    parent,
                    pointer,
                    _charge: charge,
                });
            }
            offer(&ledger, &mut readers, &frame)?;
        }
        let [input, selected] = stored;
        let Some(first) = input.filter(|_| sound[0]) else {
            return Ok(None);
        };
        let [input, end] = readers;
        let end = end.filter(|_| {
            sound[1] && selected.is_some_and(|held| held.names(first.key, &first.parent))
        });
        let detail = [finished(identity, input)?, finished(identity, end)?];
        let Some(history) = detail.iter().flatten().next() else {
            return Ok(None);
        };
        if history.admission.source.is_some() {
            return Ok(None);
        }
        let verifier = history.admission.identity.verifier.uid.as_ref();
        let place = self.place(&first.parent, verifier.map(CardUid::as_str))?;
        Ok(place.kept().then(|| Delivered {
            identity: identity.to_owned(),
            place,
            detail,
        }))
    }

    /// The row standing in for a direct execution's version until that is
    /// published: what its frames repeat in `parent`, its `verifier`, and null
    /// for everything only the version knows.
    ///
    /// # Errors
    /// Returns the Arrow error of a column that does not convert, that of
    /// evaluating a filter, and [`DataFusionError::ResourcesExhausted`] when it
    /// does not fit.
    fn place(&self, parent: &RecordBatch, verifier: Option<&str>) -> DataFusionResult<Place> {
        let columns = self.versions.fields().iter().map(|field| {
            let text = |value: Option<&str>| Arc::new(StringArray::from(vec![value])) as ArrayRef;
            let column = match field.name().as_str() {
                "origin" => text(Some(DIRECT)),
                "verifier_card_uid" => text(verifier),
                name => match parent.column_by_name(name) {
                    Some(column) => Arc::clone(column),
                    None => return Ok(new_null_array(field.data_type(), 1)),
                },
            };
            cast(&column, field.data_type())
        });
        let columns = columns.collect::<Result<Vec<_>, _>>()?;
        let fields = self.versions.fields().iter();
        let fields: Vec<Field> = fields
            .map(|field| Field::clone(field).with_nullable(true))
            .collect();
        let batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)?;
        let charge = self
            .ledger
            .try_charge(batch.get_array_memory_size() as u64)
            .map_err(|refusal| pressure(&refusal))?;
        let versions = Versions::new(batch, self.keep.as_ref(), charge)?;
        Ok(Place {
            versions: Arc::new(versions),
            row: 0,
        })
    }
}

/// What the frame at `row` of `batch` repeats from its execution, copied out.
///
/// # Errors
/// Returns the Arrow error of a missing column.
fn attribution(batch: &RecordBatch, row: usize) -> DataFusionResult<RecordBatch> {
    let row = UInt32Array::from_iter_values(u32::try_from(row).ok());
    let names = ["execution_id", "admission_at"].into_iter();
    let columns = names
        .chain(SHARED_DIMENSIONS)
        .chain(ATTRIBUTED)
        .map(|name| {
            let column = batch.column_by_name(name);
            let column =
                column.ok_or_else(|| ArrowError::SchemaError(format!("no {name} column")))?;
            Ok((name, take(column, &row, None)?, true))
        });
    let columns = columns.collect::<Result<Vec<_>, ArrowError>>()?;
    Ok(RecordBatch::try_from_iter_with_nullable(columns)?)
}

/// A reader of the history of `key` that `pointer` ends.
///
/// # Errors
/// Returns [`DataFusionError::ResourcesExhausted`] when it does not fit.
fn opened(
    ledger: &ByteLedger,
    key: HistoryKey,
    pointer: Pointer,
) -> DataFusionResult<HistoryReader> {
    HistoryReader::new(ledger, &[(key, pointer)]).map_err(|refusal| pressure(&refusal))
}

/// Give `frame` to those of `readers`, the input's and the end's, that can
/// need it, each copy charged before it is made.
///
/// # Errors
/// Returns [`DataFusionError::ResourcesExhausted`] when one does not fit.
fn offer(
    ledger: &ByteLedger,
    readers: &mut [Option<HistoryReader>; 2],
    frame: &Frame<'_>,
) -> DataFusionResult<()> {
    let [input, selected] = readers;
    let input = input
        .as_mut()
        .filter(|_| frame.header.pointer.revision == 0);
    for reader in input.into_iter().chain(selected) {
        let charge = ledger
            .try_charge(frame.bytes.len() as u64)
            .map_err(|refusal| pressure(&refusal))?;
        reader.take(HeldFrame::new(frame.clone().into_owned(), charge));
    }
    Ok(())
}

/// The history `reader` read of `identity`; `None`, logged, when it is absent,
/// incomplete or corrupt.
///
/// # Errors
/// Returns [`DataFusionError::ResourcesExhausted`] when it does not fit.
fn finished(identity: &str, reader: Option<HistoryReader>) -> DataFusionResult<Option<History>> {
    match reader.and_then(|reader| reader.finish().next()) {
        Some((_, Ok(history))) => Ok(Some(history)),
        Some((_, Err(HistoryError::Pressure(refusal)))) => Err(pressure(&refusal)),
        Some((_, Err(error))) => {
            tracing::warn!(
                execution_id = identity,
                %error,
                "an execution's selected history cannot be used"
            );
            Ok(None)
        }
        None => Ok(None),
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

    /// Stage the current version of `execution`, once its input was activated.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when it does not fit.
    fn summary(&mut self, execution: &Execution) -> DataFusionResult<()> {
        if execution.lifecycle.input.is_none() {
            return Ok(());
        }
        let status = <&'static str>::from(execution.lifecycle.status);
        self.stage(&execution.place, vec![Cell::text(Some(status))])
    }

    /// Stage the rows of the published `execution`, from the `detail` its
    /// version selects.
    ///
    /// # Errors
    /// As [`Self::records`].
    fn history(
        &mut self,
        identity: &str,
        execution: &Execution,
        detail: Detail,
    ) -> DataFusionResult<()> {
        self.records(identity, &execution.place, detail, execution.won())
    }

    /// Stage the rows of a direct execution no version of which was read. The
    /// outcome its history ends with is the one it won with.
    ///
    /// # Errors
    /// As [`Self::records`].
    fn delivered(&mut self, delivered: Delivered) -> DataFusionResult<()> {
        let Delivered {
            identity,
            place,
            detail,
        } = delivered;
        let [_, selected] = &detail;
        let end = selected
            .as_ref()
            .and_then(|end| end.state.terminal.as_ref());
        let won = end.map(|end| end.result_id);
        self.records(&identity, &place, detail, won)
    }

    /// Stage the granted rows of the execution at `place`: its input, and the
    /// progress and the outcome of the revision it ended at, the latter when
    /// it is the one it `won` with. Neither is shown when it is another.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when a row does not
    /// fit, and the encoding error of a value.
    fn records(
        &mut self,
        identity: &str,
        place: &Place,
        [input, selected]: Detail,
        won: Option<VerificationResultId>,
    ) -> DataFusionResult<()> {
        let kinds = self.source.kinds();
        if let Some(history) = input {
            let _copies = self.copies(&history)?;
            self.input(place, history)?;
        }
        let Some(history) = selected else {
            return Ok(());
        };
        let end = history.state.terminal.as_ref();
        if won.is_some() && won != end.map(|end| end.result_id) {
            tracing::warn!(
                execution_id = identity,
                "the published result is not the one its history holds"
            );
            return Ok(());
        }
        let _copies = self.copies(&history)?;
        if let (true, Some(result_id), Some(end)) = (kinds.output, won, end) {
            let mut output = serde_json::to_value(&end.outcome).map_err(external)?;
            if let Value::Object(output) = &mut output {
                output.remove("verdict");
            }
            self.stage(
                place,
                vec![
                    Cell::text(Some(OUTPUT)),
                    Cell::text(Some(result_id.to_string())),
                    Cell::Variant(None),
                    Cell::Variant(None),
                    Cell::Variant(None),
                    variant(Some(&output))?,
                ],
            )?;
        }
        if kinds.progress {
            let value = progress(history.state, won.is_some()).map_err(external)?;
            self.stage(
                place,
                vec![
                    Cell::text(Some(PROGRESS)),
                    Cell::text(None::<&str>),
                    Cell::Variant(None),
                    Cell::Variant(None),
                    variant(Some(&value))?,
                    Cell::Variant(None),
                ],
            )?;
        }
        Ok(())
    }

    /// Room for a value of `history` as it is built and then encoded, neither
    /// larger than what the history occupies decoded.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when there is none.
    fn copies(&self, history: &History) -> DataFusionResult<ByteCharge> {
        self.ledger
            .try_charge(2 * history.memory.bytes())
            .map_err(|refusal| pressure(&refusal))
    }

    /// Stage the activated input `history` admitted, beside the version at
    /// `place`.
    ///
    /// # Errors
    /// Returns [`DataFusionError::ResourcesExhausted`] when the row does not
    /// fit, and the encoding error of a value.
    fn input(&mut self, place: &Place, history: History) -> DataFusionResult<()> {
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
                Cell::text(Some("input")),
                Cell::text(None::<&str>),
                variant(Some(&inputs))?,
                variant(activation.as_ref())?,
                Cell::Variant(None),
                Cell::Variant(None),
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
                let stored: Option<Vec<_>> = held
                    .iter()
                    .map(|held| held.batch.column_by_name(name).map(AsRef::as_ref))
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

/// The recorded progress a `progress` row shows of an ended execution.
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

/// The progress of `state` a reader granted that kind may see.
///
/// It leaves out what is kept only to recover the execution: where a
/// publication's bytes are stored and the call that made it, frozen fanout
/// items, Agent session turns, and the counters of unfinished attempts. It
/// also leaves out the outcome, which only an `output` row shows, and
/// names its result only when the execution `won`, so one a loser had
/// recorded is not mentioned.
///
/// # Errors
/// Returns the JSON error of a value that does not encode.
fn progress(state: ExecutionState, won: bool) -> Result<Value, serde_json::Error> {
    // Named in full, so a new field is shown only once someone decides so.
    let ExecutionState {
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
