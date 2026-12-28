//! Turns one expired pending group of a `group_end` binding into a group
//! execution.
//!
//! [`GroupPoller`] serves one pending group claimed by
//! [`VerifierExecutionQueue::claim_due_group`]. One Bifrost statement reads
//! the identities of every input and result row of the group for the
//! binding's exact source tuples admitted before the group's PostgreSQL due
//! time, the exclusive cutoff of its cumulative history. Inputs deduplicate
//! by execution and results by result ID at their earliest ingest; each
//! execution's selected result is its latest visible one by
//! `(wyrd_ingested_at, result_id)`. Per source slot one list holds every
//! source execution with a selected input or result, ordered by the group
//! Verifier's pinned `order_by` key when it declares one, then by the input's
//! server-recorded `recorded_at`, then execution ID. Ingest time never orders
//! a list: Scribe stamps it once per batch and promises no cross-batch order.
//! Inputs are staged before results and outputs before their summaries, so a
//! visible result without its input or output means the read caught rows
//! mid-publication; that read selects nothing and the group is retried. The
//! selection is recorded once, as the group execution's own input record
//! ([`GroupSelector`]), and resolved into values only when the execution
//! runs; PostgreSQL keeps only its content digest, which makes an unchanged
//! re-read enqueue nothing, whatever its cutoff. Every row time is Bifrost's
//! managed `wyrd_ingested_at`, stamped from PostgreSQL. Every read runs as
//! the tenant's internal read principal ([`SystemReadAuthority`]), granted
//! only the verification tables it reads and serving the binding owner, so no
//! owner grant can block it; the owner filter stays in the statement.
//!
//! Where the queue selects progress the same rows come from the published
//! lifecycle and the stored history instead ([`history`]), and the selection
//! is the group execution's admitted input.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow::array::{Array, BooleanArray, RecordBatch, TimestampMicrosecondArray};
use arrow::util::display::array_value_to_string;
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::card::verifier::{OrderBy, PathSegment, SourceText};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ExecutionId, IdError, SlotName, VerificationResultId};
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryTerminalOutcome};
use wyrd_spec::verification::GroupEndSettings;
use wyrd_spec::verification::execution::InputDeclaration;
use wyrd_sql::queries::verifier_executions::{
    DueGroup, ExecutionAuthority, GroupSelection, GroupedAdmission, PinnedGroup, Prepared,
    VerifierExecutionQueue,
};
use wyrd_sql::{SqlError, TenantConn};

use self::history::Evidence;
use super::cache::{Db, Target};
use super::drift::ObservationWindow;
use super::history::{HISTORY_TABLE, Window};
use super::inputs::{GroupSelector, InputResolver, SelectionRange, SlotSelection, SourceRef};
use super::published::EXECUTIONS_TABLE;
use super::results::{InputRecord, ResultPayloadBuilder, ResultRun};
use crate::domain_state::VerificationState;
use wyrd_server_auth::SystemReadAuthority;
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};
use wyrd_server_outbox::ResultRow;

mod history;
pub(crate) mod values;

/// Why one pending group was not handed off.
#[derive(Debug, thiserror::Error)]
pub enum GroupPollError {
    /// A Postgres statement failed; the caller's transaction is unusable.
    #[error(transparent)]
    Sql(#[from] SqlError),
    /// The internal read authority could not be built, or a Bifrost read
    /// failed, was refused, was degraded, or returned malformed rows; the
    /// caller rolls back so the group stays pending.
    #[error("group snapshot read failed: {0}")]
    Read(String),
    /// The read saw results of these source executions without their inputs
    /// or outputs, which are staged first, so it caught rows
    /// mid-publication; nothing was selected and a later read sees them.
    #[error("group snapshot saw results without inputs or outputs: {0:?}")]
    Incomplete(Vec<ExecutionId>),
}

impl From<WyrdError> for GroupPollError {
    /// Every query failure, a refusal of the internal reader included, is a
    /// retryable [`Self::Read`] naming its stable code.
    fn from(error: WyrdError) -> Self {
        Self::Read(format!("{}: {error}", error.code()))
    }
}

/// A new group execution's selection, which only the scheduler can stage.
pub struct GroupInput(pub(crate) Selection);

/// What a [`GroupInput`] is staged as.
pub(crate) enum Selection {
    /// Its input record.
    Recorded(ResultRow),
    /// What its history is admitted with, and the exact Verifier and subject
    /// it runs, where the queue selects progress.
    Selected(GroupSelector, Arc<Target>),
}

/// Owner of the Bifrost read that selects one pending group's sources.
pub struct GroupPoller {
    /// Server state owning the Bifrost catalog and query service.
    state: VerificationState,
    /// Deadline of one Bifrost statement.
    query_timeout: Duration,
}

impl GroupPoller {
    /// Build a poller reading through `state`, bounding every statement by
    /// `query_timeout`.
    #[must_use]
    pub const fn new(state: VerificationState, query_timeout: Duration) -> Self {
        Self {
            state,
            query_timeout,
        }
    }

    /// Select one snapshot of the claimed pending group `due` and prepare its
    /// group execution under the owner's accepted `authority`, writing
    /// nothing.
    ///
    /// The statement runs as the tenant's `system` principal holding
    /// `bifrost_query:read` on exactly the registered verification inputs,
    /// results, and outputs tables, recorded as serving the owner; the
    /// owner's own grants play no part in the read. It reads rows admitted
    /// before `due.due_at`. A tenant without a results table is read from
    /// inputs alone. An unchanged snapshot answers with its existing
    /// execution; a new one is a candidate that keeps `authority` for its
    /// work, consumes `due`'s pending generation when admitted, and comes
    /// with its selection for the caller to stage. A read
    /// showing a result without its execution's input or output selects
    /// nothing.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Sql`] when a Postgres statement fails and
    /// [`GroupPollError::Read`] when the read authority cannot be built, the
    /// read fails, is refused or degraded, a stored declaration or row is
    /// malformed, or the selector record cannot be encoded, and
    /// [`GroupPollError::Incomplete`] naming the executions whose results
    /// were visible without their inputs or outputs.
    ///
    /// The `verification.group.snapshot` span carries the tenant, binding,
    /// group, rows read, and source executions selected; the Bifrost read is
    /// timed into the group snapshot histogram by outcome and the selected
    /// source count into the snapshot sources histogram.
    #[tracing::instrument(
        name = "verification.group.snapshot",
        skip_all,
        fields(
            tenant = %conn.data_tenant_id(),
            binding_id = %due.binding_id,
            group_id = %due.group_id,
            rows = tracing::field::Empty,
            sources = tracing::field::Empty,
        )
    )]
    pub async fn poll(
        &self,
        conn: &mut TenantConn<'_>,
        queue: &VerifierExecutionQueue,
        due: &DueGroup,
        authority: &ExecutionAuthority,
        system: PrincipalId,
    ) -> Result<Prepared<(GroupedAdmission, GroupInput)>, GroupPollError> {
        let sources = Sources::new(&due.settings, &due.owner_card_uid.to_string())?;
        let selected = self.state.postgres.wyrd().selects_progress();
        let selector = if selected {
            self.select_published(conn, due, &sources, authority, system)
                .await?
        } else {
            self.select_recorded(conn, due, &sources, authority, system)
                .await?
        };
        let pinned = PinnedGroup::new(
            due.binding_id,
            due.group_id.clone(),
            selector
                .slots
                .iter()
                .map(|(slot, selection)| {
                    let executions = selection
                        .executions
                        .iter()
                        .map(|source| (source.execution_id, source.result_id))
                        .collect();
                    let reference = selection.reference.clone();
                    (
                        slot.clone(),
                        GroupSelection {
                            reference,
                            executions,
                        },
                    )
                })
                .collect(),
        )
        .map_err(SqlError::from)?;
        let admission = match queue
            .prepare_group(
                conn,
                due.binding_id,
                &pinned,
                authority,
                Some(due.generation),
            )
            .await
            .map_err(SqlError::from)?
        {
            Prepared::Candidate(admission) => admission,
            Prepared::Existing(execution_id) => return Ok(Prepared::Existing(execution_id)),
            Prepared::Refused(refusal) => return Ok(Prepared::Refused(refusal)),
        };
        let input = if selected {
            let tenant = conn.data_tenant_id();
            let cards = self.state.verification.verifier_cards();
            let db = Db::Conn(conn.transaction());
            match cards
                .resolve(db, tenant, &due.verifier_card_uid, &due.card_uid)
                .await?
            {
                Ok(target) => Selection::Selected(selector, target),
                Err(refusal) => return Ok(Prepared::Refused(refusal)),
            }
        } else {
            Selection::Recorded(Self::record(due, admission.execution_id, &selector)?)
        };
        Ok(Prepared::Candidate((admission, GroupInput(input))))
    }

    /// The reader of `tables` as the tenant's `system` principal, serving
    /// `authority`.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Read`] when its authority cannot be built.
    async fn reader(
        &self,
        tenant: DataTenantId,
        authority: &ExecutionAuthority,
        system: PrincipalId,
        tables: &[&str],
    ) -> Result<Reader, GroupPollError> {
        let tables: Vec<_> = tables
            .iter()
            .map(|name| TableRef::new(BifrostNamespace::Verification, *name))
            .collect();
        let read = SystemReadAuthority::resolve(
            &self.state.bifrost,
            &self.state.postgres,
            tenant,
            Some(system),
            &tables,
        )
        .await
        .map_err(|error| GroupPollError::Read(error.to_string()))?
        .serving(authority.authority());
        Ok(Reader {
            query: AuthorizedQueryRunner::new(
                Arc::clone(&self.state.bifrost),
                read.into_context(),
                CancellationToken::new(),
            ),
            deadline_ms: i64::try_from(self.query_timeout.as_millis()).unwrap_or(i64::MAX),
        })
    }

    /// Select `due`'s snapshot of `sources` from the recorded inputs, results
    /// and outputs.
    ///
    /// # Errors
    /// As [`Self::poll`], but for its statements in Postgres.
    async fn select_recorded(
        &self,
        conn: &TenantConn<'_>,
        due: &DueGroup,
        sources: &Sources,
        authority: &ExecutionAuthority,
        system: PrincipalId,
    ) -> Result<GroupSelector, GroupPollError> {
        let tables = ["execution_inputs", "results", "execution_outputs"];
        let reader = self
            .reader(conn.data_tenant_id(), authority, system, &tables)
            .await?;
        let group = format!(
            "group_id = {} AND wyrd_ingested_at < {}",
            ObservationWindow::text(due.group_id.as_str()),
            ObservationWindow::instant(due.due_at),
        );
        let started = Instant::now();
        let batches = match reader.run(&sources.read(&group, true)).await {
            Err(GroupPollError::Read(error)) if error.contains(TABLE_NOT_FOUND) => {
                match reader.run(&sources.read(&group, false)).await {
                    Err(GroupPollError::Read(error)) if error.contains(TABLE_NOT_FOUND) => {
                        Ok(Vec::new())
                    }
                    batches => batches,
                }
            }
            batches => batches,
        };
        let batches = timed(started, batches)?;
        let visible = sources.decode(&batches)?;
        visible.observe(batches.iter().map(RecordBatch::num_rows).sum())?;
        let mut lists = visible.lists(sources);
        if let Some(order) = &sources.order {
            let resolver = InputResolver::new(&reader.query, Some(reader.deadline_ms));
            let list = &mut lists[order.tuple];
            let keys = order.resolve(list, &resolver).await?;
            order.sort(list, keys);
        }
        Ok(visible.selector(sources, due, &lists))
    }

    /// Select `due`'s snapshot of `sources` from their published lifecycle
    /// and stored history, in one Bifrost statement and none in Postgres.
    ///
    /// # Errors
    /// As [`Self::poll`], but for its statements in Postgres.
    #[tracing::instrument(name = "verification.group.select", skip_all)]
    async fn select_published(
        &self,
        conn: &TenantConn<'_>,
        due: &DueGroup,
        sources: &Sources,
        authority: &ExecutionAuthority,
        system: PrincipalId,
    ) -> Result<GroupSelector, GroupPollError> {
        let tenant = conn.data_tenant_id();
        let tables = [EXECUTIONS_TABLE, HISTORY_TABLE];
        let reader = self.reader(tenant, authority, system, &tables).await?;
        let ledger = self.state.resources.memory();
        // Declared before the read, so its buffers are gone first.
        let mut window = Window::open(ledger).map_err(malformed)?;
        let mut evidence = Evidence::new(tenant, sources, due, ledger);
        let started = Instant::now();
        let read = reader
            .query
            .run_paced(
                reader.request(&history::statement(sources, due)),
                |encoded| Ok(window.admit(encoded)?),
                |batch| {
                    let taken = evidence.take(&batch);
                    std::future::ready(
                        taken.map_err(|error| WyrdError::internal(error.to_string())),
                    )
                },
            )
            .await;
        let read = match read {
            Ok(outcome) => succeeded(outcome.terminal.outcome),
            // A tenant that never recorded an execution has no source.
            Err(error) if error.code() == TABLE_NOT_FOUND => Ok(()),
            Err(error) => Err(error.into()),
        };
        timed(started, read)?;
        let rows = evidence.rows;
        let (visible, mut keys) = evidence.finish()?;
        visible.observe(rows)?;
        let mut lists = visible.lists(sources);
        if let Some(order) = &sources.order {
            let list = &mut lists[order.tuple];
            let keys = list.iter().map(|(id, _)| keys.remove(id)).collect();
            order.sort(list, keys);
        }
        Ok(visible.selector(sources, due, &lists))
    }

    /// The plan of the statement [`Self::poll`] selects `due`'s sources from
    /// published lifecycles with, run to its end so each scan reports the
    /// files it opened.
    ///
    /// # Errors
    /// As [`Self::poll`].
    #[cfg(any(test, feature = "test-support"))]
    pub async fn plan_for_test(
        &self,
        tenant: DataTenantId,
        due: &DueGroup,
        authority: &ExecutionAuthority,
        system: PrincipalId,
    ) -> Result<String, GroupPollError> {
        let sources = Sources::new(&due.settings, &due.owner_card_uid.to_string())?;
        let tables = [EXECUTIONS_TABLE, HISTORY_TABLE];
        let reader = self.reader(tenant, authority, system, &tables).await?;
        let statement = reader.request(&history::statement(&sources, due));
        Ok(crate::history::explain(&reader.query, statement).await?)
    }

    /// The `origin = group` input record of new execution `execution_id`,
    /// holding `selector`.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Read`] when the selector cannot be encoded.
    fn record(
        due: &DueGroup,
        execution_id: ExecutionId,
        selector: &GroupSelector,
    ) -> Result<ResultRow, GroupPollError> {
        let now = Utc::now();
        ResultPayloadBuilder::new(
            ResultRun {
                execution_id,
                run_id: None,
                // The inputs row records no Verifier version.
                verifier_version: "",
                card_uid: &due.card_uid,
                subject: due.subject.as_ref(),
                owner_card_uid: Some(&due.owner_card_uid),
                group_id: Some(&due.group_id),
                deployment_environment: None,
                binding_id: Some(due.binding_id),
                trigger: None,
                window: None,
            },
            &due.verifier_card_uid,
            now,
            now,
        )
        .inputs(InputRecord::Group(selector))
        .map_err(|error| GroupPollError::Read(error.to_string()))
    }
}

/// The internal reader of one pending group.
struct Reader {
    /// The internal read principal every statement runs through.
    query: AuthorizedQueryRunner,
    /// Deadline of one statement, in milliseconds.
    deadline_ms: i64,
}

impl Reader {
    /// Run `sql` and collect its batches.
    ///
    /// # Errors
    /// Returns the query's error as [`GroupPollError::from`] classifies it,
    /// or [`GroupPollError::Read`] when the terminal is degraded, since a snapshot missing a live source is not
    /// the visible evidence.
    async fn run(&self, sql: &str) -> Result<Vec<RecordBatch>, GroupPollError> {
        let mut batches = Vec::new();
        let outcome = self
            .query
            .run_with(self.request(sql), |batch| {
                batches.push(batch);
                Ok(())
            })
            .await
            .map_err(GroupPollError::from)?;
        succeeded(outcome.terminal.outcome)?;
        Ok(batches)
    }

    /// The request of `sql` under this reader's deadline.
    fn request(&self, sql: &str) -> BifrostQueryRequest {
        BifrostQueryRequest {
            params: Vec::new(),
            sql: sql.to_owned(),
            deadline_ms: Some(self.deadline_ms),
            profile: false,
            row_limit: None,
        }
    }
}

/// Accept only a statement that ended in full success.
///
/// # Errors
/// Returns [`GroupPollError::Read`] for a degraded `terminal`, since a
/// snapshot missing a live source is not the visible evidence.
fn succeeded(terminal: QueryTerminalOutcome) -> Result<(), GroupPollError> {
    if terminal == QueryTerminalOutcome::Success {
        return Ok(());
    }
    Err(GroupPollError::Read(format!("terminal {terminal:?}")))
}

/// `read`, begun at `started`, once timed into the snapshot histogram.
///
/// # Errors
/// Returns the read's own.
fn timed<T>(started: Instant, read: Result<T, GroupPollError>) -> Result<T, GroupPollError> {
    metrics::histogram!(
        wyrd_server_foundation::metrics::VERIFICATION_GROUP_SNAPSHOT_SECONDS,
        "outcome" => if read.is_ok() { "ok" } else { "error" }
    )
    .record(started.elapsed().as_secs_f64());
    read
}

/// One binding's source slots and the distinct source tuples they read.
struct Sources {
    /// Every source slot of the group Verifier.
    slots: Vec<SourceSlot>,
    /// Distinct `(card_uid, verifier_card_uid)` source bindings, in slot
    /// order, as their columns store them.
    tuples: Vec<(String, String)>,
    /// The owner and source-tuple filter of every source read.
    eligible: String,
    /// The pinned input-key `order_by`, when the group Verifier declares
    /// one; `recorded_at` is the default order and needs none.
    order: Option<Order>,
}

/// A group Verifier's declared input-key list order: a key read from one
/// source slot's values.
struct Order {
    /// Index into [`Sources::tuples`] of the ordered source binding.
    tuple: usize,
    /// The ordered slot and its authored source, whose values hold the key.
    slot: (SlotName, SourceText),
    /// Path from that slot's value to the key.
    path: Vec<PathSegment>,
}

/// One source execution and its selected result, in list position.
type Listed = (ExecutionId, Option<VerificationResultId>);

impl Order {
    /// Stably sort `list` by each execution's key in `keys`, aligned to
    /// `list`, so equal keys keep their default order.
    fn sort(&self, list: &mut Vec<Listed>, keys: Vec<Option<Value>>) {
        let mut keyed: Vec<_> = list.drain(..).zip(keys).collect();
        keyed.sort_by(|(_, left), (_, right)| Self::compare(left.as_ref(), right.as_ref()));
        list.extend(keyed.into_iter().map(|(listed, _)| listed));
    }

    /// The key of each execution of `list`, its values resolved through
    /// `resolver` as the execution will resolve them.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Read`] when a value read fails and
    /// [`GroupPollError::Incomplete`] when a source's records are not visible
    /// yet.
    async fn resolve(
        &self,
        list: &[Listed],
        resolver: &InputResolver<'_>,
    ) -> Result<Vec<Option<Value>>, GroupPollError> {
        let (slot, reference) = &self.slot;
        let probe = BTreeMap::from([(
            slot.clone(),
            SlotSelection {
                reference: reference.clone(),
                executions: list.iter().map(|listed| source(*listed)).collect(),
            },
        )]);
        let Some(mut resolved) = resolver.slots(&probe).await? else {
            return Err(GroupPollError::Incomplete(
                list.iter().map(|(execution, _)| *execution).collect(),
            ));
        };
        let values = match resolved.remove(slot) {
            Some(InputDeclaration::Json {
                value: Value::Array(values),
            }) => values,
            _ => Vec::new(),
        };
        Ok(values
            .iter()
            .map(|value| self.key(value).cloned())
            .collect())
    }

    /// The key `value` sorts by: the value at [`Self::path`], absent when
    /// the path does not resolve.
    fn key<'v>(&self, value: &'v Value) -> Option<&'v Value> {
        self.path
            .iter()
            .try_fold(value, |value, segment| match segment {
                PathSegment::Field(name) => value.get(name),
                PathSegment::Index(index) => value.get(index),
                PathSegment::Wildcard => None,
            })
    }
    /// Compares two keys: numbers ascending, then strings ascending, then
    /// any other or missing key, which compare equal.
    fn compare(left: Option<&Value>, right: Option<&Value>) -> std::cmp::Ordering {
        /// The class of a key and its number, for cross-class ordering.
        fn class(key: Option<&Value>) -> (u8, f64) {
            match key {
                Some(Value::Number(number)) => (0, number.as_f64().unwrap_or(f64::NAN)),
                Some(Value::String(_)) => (1, 0.0),
                _ => (2, 0.0),
            }
        }
        let ((left_class, left_number), (right_class, right_number)) = (class(left), class(right));
        left_class
            .cmp(&right_class)
            .then(left_number.total_cmp(&right_number))
            .then_with(|| match (left, right) {
                (Some(Value::String(left)), Some(Value::String(right))) => left.cmp(right),
                _ => std::cmp::Ordering::Equal,
            })
    }
}

/// One source slot: what it reads, from which source tuple.
struct SourceSlot {
    /// The group Verifier slot it fills.
    name: SlotName,
    /// The authored declaration, recorded in the selector.
    reference: SourceText,
    /// Index into [`Sources::tuples`].
    tuple: usize,
}

impl Sources {
    /// Parse the pinned source declarations of `settings`.
    ///
    /// Slots of one source binding share one tuple, so their lists hold the
    /// same executions in the same order.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Read`] when a pinned declaration no longer
    /// parses or the pinned `order_by` names no source slot.
    fn new(settings: &GroupEndSettings, owner: &str) -> Result<Self, GroupPollError> {
        let mut tuples: Vec<(String, String)> = Vec::new();
        let mut slots = Vec::new();
        for (name, source) in &settings.sources {
            source.reference.parse().map_err(malformed)?;
            let key = (
                source.card_uid.to_string(),
                source.verifier_card_uid.to_string(),
            );
            let tuple = tuples
                .iter()
                .position(|known| *known == key)
                .unwrap_or_else(|| {
                    tuples.push(key);
                    tuples.len() - 1
                });
            slots.push(SourceSlot {
                name: name.clone(),
                reference: source.reference.clone(),
                tuple,
            });
        }
        let any = tuples
            .iter()
            .map(|(card, verifier)| {
                format!(
                    "(subject_card_uid = {} AND verifier_card_uid = {})",
                    ObservationWindow::text(card),
                    ObservationWindow::text(verifier)
                )
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let eligible = format!(
            "workload_card_uid = {} AND ({})",
            ObservationWindow::text(owner),
            if any.is_empty() { "false" } else { &any }
        );
        let order = match &settings.order_by {
            Some(OrderBy::Input(order)) => Some(order),
            Some(OrderBy::RecordedAt) | None => None,
        };
        let order = order
            .map(|order| {
                slots
                    .iter()
                    .find(|slot| Some(&slot.name) == order.slot())
                    .map(|slot| Order {
                        tuple: slot.tuple,
                        slot: (slot.name.clone(), slot.reference.clone()),
                        path: order.path.clone(),
                    })
                    .ok_or_else(|| malformed(format!("order_by {order} names no source slot")))
            })
            .transpose()?;
        Ok(Self {
            slots,
            tuples,
            eligible,
            order,
        })
    }

    /// The one statement reading the identities of every source row
    /// matching `group`: `(surface, subject_card_uid, verifier_card_uid,
    /// execution_id, result_id, at, recorded, complete)`, inputs alone
    /// without a `results` table. `at` is the managed `wyrd_ingested_at`;
    /// `recorded` is the server-recorded input time, or a result's execution
    /// start; `complete` is whether a result's output record is visible. No
    /// payload is read: values are resolved when the execution runs.
    // ponytail: reads every row identity of the group's history, growing
    // with its size; page it if the group-end benchmark shows one read matters.
    fn read(&self, group: &str, results: bool) -> String {
        let inputs = format!(
            "SELECT 'i' AS surface, subject_card_uid, verifier_card_uid, execution_id, \
             CAST(NULL AS VARCHAR) AS result_id, wyrd_ingested_at AS at, \
             recorded_at AS recorded, true AS complete \
             FROM bifrost.verification.execution_inputs WHERE {} AND {group}",
            self.eligible,
        );
        if !results {
            return inputs;
        }
        format!(
            "{inputs} UNION ALL SELECT 'r' AS surface, subject_card_uid, verifier_card_uid, \
             execution_id, result_id, wyrd_ingested_at AS at, started_at AS recorded, \
             result_id IN (SELECT result_id FROM bifrost.verification.execution_outputs) \
             AS complete \
             FROM bifrost.verification.results WHERE {} AND {group}",
            self.eligible,
        )
    }

    /// The source tuple of `row` in `batch`, `None` for a row of no tuple.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Read`] when a tuple column is missing or
    /// malformed.
    fn tuple(&self, batch: &RecordBatch, row: usize) -> Result<Option<usize>, GroupPollError> {
        let card = text(batch, "subject_card_uid", row)?;
        let verifier = text(batch, "verifier_card_uid", row)?;
        Ok(self.tuples.iter().position(|(c, v)| {
            card.as_deref() == Some(c.as_str()) && verifier.as_deref() == Some(v.as_str())
        }))
    }

    /// Decode the rows of one group read into its logical rows; rows of no
    /// source tuple are dropped.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Read`] when a column is missing or a value
    /// is malformed.
    fn decode(&self, batches: &[RecordBatch]) -> Result<Visible, GroupPollError> {
        let mut visible = Visible::default();
        for batch in batches {
            let times = times(batch, "at")?;
            let recorded = self::times(batch, "recorded")?;
            let complete: &BooleanArray = column(batch, "complete")?
                .as_any()
                .downcast_ref()
                .ok_or_else(|| GroupPollError::Read("complete is not a boolean".to_owned()))?;
            for row in 0..batch.num_rows() {
                let Some(tuple) = self.tuple(batch, row)? else {
                    continue;
                };
                let execution = id(batch, row)?;
                let at = instant(times, row)?;
                let recorded = instant(recorded, row)?;
                if text(batch, "surface", row)?.as_deref() == Some("r") {
                    let result = text(batch, "result_id", row)?
                        .ok_or_else(|| GroupPollError::Read("null result_id".to_owned()))?
                        .parse()
                        .map_err(|error: IdError| malformed(error))?;
                    visible.result(result, tuple, execution, at, recorded);
                    if !(complete.is_valid(row) && complete.value(row)) {
                        visible.unfinished.insert(execution);
                    }
                } else {
                    visible.input(tuple, execution, at, recorded);
                }
            }
        }
        Ok(visible)
    }
}

/// One visible row at its earliest ingest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Earliest {
    /// Its earliest managed `wyrd_ingested_at`.
    at: DateTime<Utc>,
    /// That row's server-recorded input time, or its result's execution
    /// start, which orders lists.
    recorded: DateTime<Utc>,
}

impl Earliest {
    /// Insert `row` under `key`, or keep the earlier-ingested row.
    fn keep<K: Ord, T>(rows: &mut BTreeMap<K, (T, Self)>, key: K, owner: T, row: Self) {
        match rows.entry(key) {
            Entry::Vacant(vacant) => {
                vacant.insert((owner, row));
            }
            Entry::Occupied(mut known) if row.at < known.get().1.at => {
                known.get_mut().1 = row;
            }
            Entry::Occupied(_) => {}
        }
    }
}

/// One group's logical visible rows: inputs by execution and results by
/// result ID, each at its earliest ingest.
#[derive(Debug, Default)]
struct Visible {
    /// Each source execution's tuple and earliest input.
    inputs: BTreeMap<ExecutionId, (usize, Earliest)>,
    /// Each result's tuple and execution, and its earliest row.
    results: BTreeMap<VerificationResultId, ((usize, ExecutionId), Earliest)>,
    /// Executions with a visible result whose output record is not visible.
    unfinished: BTreeSet<ExecutionId>,
}

impl Visible {
    /// Record one input row of `execution` under `tuple`, keyed by its
    /// source execution ID.
    ///
    /// An execution can appear in several Bifrost rows (replays, later
    /// files); only the earliest `wyrd_ingested_at` is kept, so the list
    /// order is stable across re-reads.
    fn input(
        &mut self,
        tuple: usize,
        execution: ExecutionId,
        at: DateTime<Utc>,
        recorded: DateTime<Utc>,
    ) {
        Earliest::keep(
            &mut self.inputs,
            execution,
            tuple,
            Earliest { at, recorded },
        );
    }

    /// Record one result row of `execution` under `tuple`, keyed by its
    /// `result` ID rather than the execution.
    ///
    /// An execution may own several results (later revisions); each result
    /// is kept separately so [`Self::executions`] can select the greatest,
    /// and each keeps only its earliest-ingested row like [`Self::input`].
    fn result(
        &mut self,
        result: VerificationResultId,
        tuple: usize,
        execution: ExecutionId,
        at: DateTime<Utc>,
        recorded: DateTime<Utc>,
    ) {
        let row = Earliest { at, recorded };
        Earliest::keep(&mut self.results, result, (tuple, execution), row);
    }

    /// Source executions with a visible result but no visible input or
    /// output, in ID order. Inputs are staged before results and outputs
    /// before summaries, so any such execution means the read missed rows
    /// still being published.
    fn incomplete(&self) -> Vec<ExecutionId> {
        let mut missing: Vec<_> = self
            .results
            .values()
            .map(|((_, execution), _)| *execution)
            .filter(|execution| !self.inputs.contains_key(execution))
            .chain(self.unfinished.iter().copied())
            .collect();
        missing.sort_unstable();
        missing.dedup();
        missing
    }

    /// Each execution of `tuple` in default list order with its selected
    /// result: by its input's recorded time, else its earliest result's
    /// execution start, then execution ID. The selected result is the
    /// greatest `(at, result_id)`.
    fn executions(&self, tuple: usize) -> Vec<Listed> {
        /// An execution's two optional ordering anchors: its input's recorded
        /// time, then its earliest result's execution start. Either is absent
        /// when the snapshot holds no such row; the input anchor wins.
        type Firsts = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);
        let mut order: BTreeMap<ExecutionId, Firsts> = BTreeMap::new();
        let mut selected: BTreeMap<ExecutionId, (DateTime<Utc>, VerificationResultId)> =
            BTreeMap::new();
        for (execution, (_, input)) in self.inputs.iter().filter(|(_, (t, _))| *t == tuple) {
            order.entry(*execution).or_default().0 = Some(input.recorded);
        }
        for (result, ((_, execution), row)) in
            self.results.iter().filter(|(_, ((t, _), _))| *t == tuple)
        {
            let first = &mut order.entry(*execution).or_default().1;
            *first = Some(first.map_or(row.recorded, |known| known.min(row.recorded)));
            let pick = (row.at, *result);
            selected
                .entry(*execution)
                .and_modify(|known| *known = (*known).max(pick))
                .or_insert(pick);
        }
        let mut list: Vec<_> = order
            .into_iter()
            .map(|(execution, (input, result))| (input.or(result), execution))
            .collect();
        list.sort_unstable();
        list.into_iter()
            .map(|(_, execution)| (execution, selected.get(&execution).map(|(_, id)| *id)))
            .collect()
    }

    /// The earliest admission time of the selected rows: every input and
    /// each execution's selected result; `None` when nothing is selected.
    fn start(&self, lists: &[Vec<Listed>]) -> Option<DateTime<Utc>> {
        let inputs = self.inputs.values().map(|(_, row)| row.at);
        let results = lists
            .iter()
            .flatten()
            .filter_map(|(_, result)| Some(self.results.get(result.as_ref()?)?.1.at));
        inputs.chain(results).min()
    }

    /// Each source tuple's executions in default list order.
    fn lists(&self, sources: &Sources) -> Vec<Vec<Listed>> {
        (0..sources.tuples.len())
            .map(|tuple| self.executions(tuple))
            .collect()
    }

    /// Record the `rows` read and the sources they show on the current span
    /// and the sources histogram.
    ///
    /// # Errors
    /// Returns [`GroupPollError::Incomplete`] naming the executions
    /// [`Self::incomplete`] finds.
    fn observe(&self, rows: usize) -> Result<(), GroupPollError> {
        let missing = self.incomplete();
        let span = tracing::Span::current();
        span.record("rows", rows);
        if !missing.is_empty() {
            return Err(GroupPollError::Incomplete(missing));
        }
        span.record("sources", self.inputs.len());
        metrics::histogram!(wyrd_server_foundation::metrics::VERIFICATION_GROUP_SNAPSHOT_SOURCES)
            .record(u32::try_from(self.inputs.len()).map_or(f64::from(u32::MAX), f64::from));
        Ok(())
    }

    /// The selector of `due` from these rows: per slot its source's list of
    /// `lists` over `[start, due_at)`.
    fn selector(&self, sources: &Sources, due: &DueGroup, lists: &[Vec<Listed>]) -> GroupSelector {
        let end = due.due_at;
        GroupSelector {
            range: SelectionRange {
                start: self.start(lists).unwrap_or(end),
                end,
            },
            slots: sources
                .slots
                .iter()
                .map(|slot| {
                    let executions = lists[slot.tuple].iter().map(|listed| source(*listed));
                    (
                        slot.name.clone(),
                        SlotSelection {
                            reference: slot.reference.clone(),
                            executions: executions.collect(),
                        },
                    )
                })
                .collect(),
        }
    }
}

/// `listed` as a selector reference.
const fn source((execution_id, result_id): Listed) -> SourceRef {
    SourceRef {
        execution_id,
        result_id,
    }
}

/// A malformed stored value as a read failure.
fn malformed(error: impl std::fmt::Display) -> GroupPollError {
    GroupPollError::Read(error.to_string())
}

/// The `name` column of `batch`.
///
/// # Errors
/// Returns [`GroupPollError::Read`] when the column is absent.
fn column<'a>(batch: &'a RecordBatch, name: &str) -> Result<&'a dyn Array, GroupPollError> {
    batch
        .column_by_name(name)
        .map(AsRef::as_ref)
        .ok_or_else(|| GroupPollError::Read(format!("no {name} column")))
}

/// Cell `row` of text column `name`, `None` when null.
///
/// # Errors
/// Returns [`GroupPollError::Read`] when the column is absent or the cell
/// cannot be displayed.
fn text(batch: &RecordBatch, name: &str, row: usize) -> Result<Option<String>, GroupPollError> {
    let column = column(batch, name)?;
    if column.is_null(row) {
        return Ok(None);
    }
    array_value_to_string(column, row)
        .map(Some)
        .map_err(malformed)
}

/// Cell `row` of the `execution_id` column.
///
/// # Errors
/// Returns [`GroupPollError::Read`] when the cell is absent, null, or not an
/// execution ID.
fn id(batch: &RecordBatch, row: usize) -> Result<ExecutionId, GroupPollError> {
    text(batch, "execution_id", row)?
        .ok_or_else(|| GroupPollError::Read("null execution_id".to_owned()))?
        .parse()
        .map_err(|error: IdError| malformed(error))
}

/// Timestamp column `name` of `batch`.
///
/// # Errors
/// Returns [`GroupPollError::Read`] when the column is absent or not
/// microsecond timestamps.
fn times<'a>(
    batch: &'a RecordBatch,
    name: &str,
) -> Result<&'a TimestampMicrosecondArray, GroupPollError> {
    column(batch, name)?
        .as_any()
        .downcast_ref()
        .ok_or_else(|| GroupPollError::Read(format!("{name} is not a microsecond timestamp")))
}

/// Instant `row` of `times`.
///
/// # Errors
/// Returns [`GroupPollError::Read`] when the cell is null or out of range.
fn instant(times: &TimestampMicrosecondArray, row: usize) -> Result<DateTime<Utc>, GroupPollError> {
    (!times.is_null(row))
        .then(|| DateTime::from_timestamp_micros(times.value(row)))
        .flatten()
        .ok_or_else(|| GroupPollError::Read("null or out-of-range row time".to_owned()))
}

/// Pure selection, ordering, and value-mapping checks of the poller; its
/// Bifrost read is proved by the grouped user journeys.
#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, TimeZone as _};
    use serde_json::json;

    use super::*;

    /// `seconds` after the fixture epoch.
    ///
    /// # Panics
    /// Never: the epoch is a valid instant.
    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0)
            .single()
            .expect("invariant: the fixture epoch is valid")
            + TimeDelta::seconds(seconds)
    }

    /// Replayed rows deduplicate at their earliest ingest; the latest
    /// visible result is selected; lists order by input time, else result
    /// time, then execution ID; executions of another tuple are excluded.
    ///
    /// # Panics
    /// Panics when a row selects or orders otherwise.
    #[test]
    fn visible_rows_select_and_order() {
        let mut ids = [(); 5].map(|()| ExecutionId::new_v7());
        ids.sort_unstable();
        let [a, b, c, d, other] = ids;
        let mut results = [(); 3].map(|()| VerificationResultId::new_v7());
        results.sort_unstable();
        let [early, late, tied] = results;
        let mut visible = Visible::default();
        visible.input(0, b, at(10), at(10));
        visible.input(0, b, at(9), at(9));
        visible.result(early, 0, b, at(12), at(12));
        visible.result(late, 0, b, at(15), at(15));
        visible.result(late, 0, b, at(20), at(20));
        visible.input(0, a, at(10), at(10));
        visible.result(tied, 0, c, at(5), at(5));
        visible.input(0, d, at(10), at(10));
        visible.input(1, other, at(1), at(1));
        assert_eq!(
            visible.executions(0),
            [(c, Some(tied)), (b, Some(late)), (a, None), (d, None)]
        );
        assert_eq!(visible.inputs[&b].1.at, at(9));
        assert_eq!(visible.results[&late].1.at, at(15));
        assert_eq!(visible.start(&[visible.executions(0)]), Some(at(1)));
        visible.unfinished.insert(d);
        assert_eq!(visible.incomplete(), [c, d]);
        assert_eq!(visible.executions(1), [(other, None)]);
    }

    /// Among results of one execution first ingested together the greatest
    /// result ID is selected, whichever was read first, and a repeat of the
    /// other ingested later does not displace it.
    ///
    /// # Panics
    /// Panics when another result is selected.
    #[test]
    fn a_tied_ingest_selects_the_greatest_result() {
        let execution = ExecutionId::new_v7();
        let mut results = [(); 2].map(|()| VerificationResultId::new_v7());
        results.sort_unstable();
        let [lesser, greater] = results;
        for order in [[lesser, greater], [greater, lesser]] {
            let mut visible = Visible::default();
            visible.input(0, execution, at(1), at(1));
            for result in order {
                visible.result(result, 0, execution, at(5), at(5));
            }
            visible.result(lesser, 0, execution, at(9), at(9));
            assert_eq!(visible.executions(0), [(execution, Some(greater))]);
        }
    }

    /// Lists order by recorded input time, not ingest time: rows of one
    /// batch share an ingest time, and a later batch may be recorded first.
    ///
    /// # Panics
    /// Panics when a list orders by ingest time or execution ID first.
    #[test]
    fn recorded_time_orders_lists() {
        let mut ids = [(); 3].map(|()| ExecutionId::new_v7());
        ids.sort_unstable();
        let [first, second, third] = ids;
        let mut visible = Visible::default();
        visible.input(0, third, at(10), at(1));
        visible.input(0, first, at(10), at(3));
        visible.input(0, second, at(5), at(2));
        assert_eq!(
            visible.executions(0),
            [(third, None), (second, None), (first, None)]
        );
    }

    /// A declared input key orders numbers, then strings, then missing or
    /// other keys; equal keys keep their default order.
    ///
    /// # Panics
    /// Panics when the declared order sorts otherwise or is unstable.
    #[test]
    fn declared_key_orders_lists() {
        let ids = [(); 7].map(|()| ExecutionId::new_v7());
        let turn = |value: Value| json!({"turn": value});
        let values = [
            turn(json!("b")),
            Value::Null,
            turn(json!(10)),
            turn(json!(2)),
            turn(json!("a")),
            turn(json!(2)),
            turn(json!(true)),
        ];
        let order = Order {
            tuple: 0,
            slot: (
                "turns".parse().expect("slot name"),
                serde_json::from_value(json!("verifiers.chat.inputs.turn")).expect("source text"),
            ),
            path: vec![PathSegment::Field("turn".to_owned())],
        };
        let mut list: Vec<_> = ids.iter().map(|id| (*id, None)).collect();
        let keys = values.iter().map(|value| order.key(value).cloned());
        order.sort(&mut list, keys.collect());
        let [b, missing, ten, two, a, two_again, other] = ids;
        assert_eq!(
            list.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [two, two_again, ten, a, b, missing, other]
        );
    }
}
