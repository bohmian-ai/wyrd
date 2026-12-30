//! The dedicated read of one execution: its published lifecycle versions and
//! its stored history, with its GitHub delivery outcome, in one statement.
//!
//! The lifecycle rows come first and decide what the rest is. A published end
//! is final, so once its recorded parent is authorized the history it selects
//! is folded as it streams and nothing else needs to be asked. Anything else
//! is still the queue's to answer: the statement stays open while the caller
//! asks it, and the pair the authorized row selects is folded from the same
//! stream. Either way frames beside the selected chain are dropped as they
//! come, however many there are. Vala validates the lifecycle and every
//! history; nothing here judges either.

use std::sync::{Mutex, MutexGuard, PoisonError};

use arrow::array::RecordBatch;
use bifrost_oracle::oracle::verification::{FrameRows, LifecycleRows};
use bifrost_oracle::tables::verification::DATA;
use vala_verify::StateError;
use vala_verify_history::{
    Disposition, History, HistoryError, HistoryKey, HistoryReader, Lifecycle, Pointer, Terminal,
    latest,
};
use wyrd_runtime::resources::ByteLedger;
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{CardUid, ExecutionId, GroupId};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::verification::VerificationExecutionStatus;
use wyrd_spec::verification::execution::GithubDelivery;
use wyrd_sql::queries::verifier_executions::ExecutionStatus;

use crate::drift::ObservationWindow;
use crate::github_delivery::outcomes::OutcomeKey;
use crate::history::{self, HISTORY_TABLE, Window, held, undecoded};
use crate::inputs::{InputOrigin, optional, parent};

mod proof;

/// The table of published lifecycle versions.
pub(crate) const EXECUTIONS_TABLE: &str = "executions";

/// One execution as it was published.
pub(crate) struct Published {
    /// Its current published version.
    pub(crate) lifecycle: Lifecycle,
    /// What admitted it.
    pub(crate) origin: InputOrigin,
    /// The application Run it judged, when it named one.
    pub(crate) run_id: Option<RunId>,
    /// What its summary says of it, input or none.
    pub(crate) summary: Summary,
    /// The trusted parent the read was authorized against.
    pub(crate) parent: CardPermissionScope,
    /// The history its terminal version selects; `None` before it ended, or
    /// when its input was never activated.
    pub(crate) history: Option<History>,
    /// The first GitHub delivery outcome recorded for its end; `None` while
    /// none is visible, or before it ended.
    pub(crate) delivery: Option<GithubDelivery>,
    /// The identity that outcome is still to be recorded under; `None` once
    /// one is visible, or before it ended.
    pub(crate) undelivered: Option<OutcomeKey>,
}

impl Published {
    /// The status queued work ended with; `None` for a direct execution,
    /// which was never queued, and for a version that records no end.
    pub(crate) fn settled(&self) -> Option<VerificationExecutionStatus> {
        let ended = self.origin != InputOrigin::DIRECT && self.lifecycle.terminal.is_some();
        ended.then_some(self.lifecycle.status)
    }
}

/// What a published execution's lifecycle rows name beside their versions.
#[derive(Debug, Clone, Default)]
pub(crate) struct Summary {
    /// The exact Verifier.
    pub(crate) verifier: Option<CardUid>,
    /// The Card whose binding or caller admitted it, when there is one.
    pub(crate) owner: Option<CardUid>,
    /// Its group, when it has one.
    pub(crate) group_id: Option<GroupId>,
    /// Whether a binding admitted it, so its end may have Operator
    /// dispatches.
    pub(crate) bound: bool,
}

/// What one read of an execution found.
pub(crate) enum Found {
    /// What was published of it, under its authorized parent: its end, or,
    /// when no queue row answers for it, its current version.
    Published(Box<Published>),
    /// No published end, but the queue row that answers instead.
    Queued {
        /// The row, whose Cards the caller authorized.
        row: Box<ExecutionStatus>,
        /// The history the row selects; `None` when it selects none.
        history: Option<Box<History>>,
        /// The first GitHub delivery outcome recorded for what it selects;
        /// `None` while none is visible.
        delivery: Option<GithubDelivery>,
    },
}

/// The reader of published executions of one tenant.
pub(crate) struct PublishedReader<'q> {
    /// Reads as the tenant's SYSTEM principal, granted both tables.
    query: &'q AuthorizedQueryRunner,
    /// The tenant.
    tenant: DataTenantId,
    /// Charged for everything a read holds.
    ledger: &'q ByteLedger,
}

impl<'q> PublishedReader<'q> {
    /// Read `tenant`'s executions with `query`, charging `ledger`.
    pub(crate) const fn new(
        query: &'q AuthorizedQueryRunner,
        tenant: DataTenantId,
        ledger: &'q ByteLedger,
    ) -> Self {
        Self {
            query,
            tenant,
            ledger,
        }
    }

    /// Read `execution` in one statement, asking `authorize` about the parent
    /// its published end records before a frame of it is decoded. `None` when
    /// nothing of it can be told from an unknown execution.
    ///
    /// Published records that name no provable parent, or contradict each
    /// other, are not an end. Without one, `queued` is asked once, between
    /// the last lifecycle row and the first frame, for the execution's queue
    /// row, whose Cards it authorizes; the rest of the statement waits.
    ///
    /// # Errors
    /// Returns the refusal of `authorize` or `queued`, the query's own
    /// refusal, and `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the
    /// published versions contradict each other or their history, a frame of
    /// the selected history is not visible, or memory for a buffer is refused.
    /// A queue row that advanced after the statement began can select a frame
    /// it does not hold; that read is refused too, never made again here.
    pub(crate) async fn read<F>(
        &self,
        execution: ExecutionId,
        authorize: impl Fn(&CardPermissionScope) -> Result<(), WyrdError> + Send,
        queued: impl Fn() -> F + Send,
    ) -> Result<Option<Found>, WyrdError>
    where
        F: Future<Output = Result<Option<ExecutionStatus>, WyrdError>> + Send,
    {
        let rows = Rows::new(self.tenant, execution, self.ledger, authorize, queued);
        self.run(rows).await
    }

    /// As [`Self::read`], when the caller already holds `execution`'s queue
    /// row `queued` and answers from it whatever was published.
    ///
    /// # Errors
    /// Returns the query's own refusal, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a frame of the
    /// selected history is not visible or memory for a buffer is refused.
    pub(crate) async fn beside(
        &self,
        execution: ExecutionId,
        queued: ExecutionStatus,
    ) -> Result<
        (
            ExecutionStatus,
            Option<Box<History>>,
            Option<GithubDelivery>,
        ),
        WyrdError,
    > {
        let mut rows = Rows::new(
            self.tenant,
            execution,
            self.ledger,
            |_: &CardPermissionScope| Ok(()),
            || std::future::ready(Ok(None)),
        );
        rows.answer(queued)?;
        match self.run(rows).await? {
            Some(Found::Queued {
                row,
                history,
                delivery,
            }) => Ok((*row, history, delivery)),
            _ => Err(unread()),
        }
    }

    /// Fold the one statement about the execution of `rows` into them.
    ///
    /// # Errors
    /// As [`Self::read`].
    async fn run<A, Q, F>(&self, rows: Rows<'_, A, Q>) -> Result<Option<Found>, WyrdError>
    where
        A: Fn(&CardPermissionScope) -> Result<(), WyrdError> + Send,
        Q: Fn() -> F + Send,
        F: Future<Output = Result<Option<ExecutionStatus>, WyrdError>> + Send,
    {
        // Declared before the query, so its buffers are gone first.
        let mut window = Window::open(self.ledger)?;
        let execution = rows.execution;
        // Each batch takes the rows out and puts them back, so nothing stays
        // locked while the queue is asked.
        let slot = Mutex::new(Some(rows));
        let read = self.query.run_paced(
            statement(execution),
            |encoded| Ok(window.admit(encoded)?),
            |batch| {
                let slot = &slot;
                async move {
                    let mut rows = locked(slot).take().ok_or_else(unread)?;
                    let taken = rows.take(&batch).await;
                    *locked(slot) = Some(rows);
                    taken
                }
            },
        );
        match read.await {
            Ok(_) => {}
            // A tenant that never recorded an execution published none.
            Err(error) if error.code() == TABLE_NOT_FOUND => {}
            Err(error) => return Err(error),
        }
        let rows = locked(&slot).take().ok_or_else(unread)?;
        rows.finish().await
    }
}

/// What `slot` holds. Nothing panics while it is locked, so a poisoned lock
/// is still whole.
fn locked<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The rows of a read were gone when they were needed, which only a batch
/// abandoned half taken leaves behind.
fn unread() -> WyrdError {
    WyrdError::internal("a published read lost its rows")
}

/// Each of the comma-separated `columns` as null, for the rows of a
/// statement's other table.
pub(crate) fn absent(columns: &str) -> String {
    let columns = columns
        .split(", ")
        .map(|column| format!("NULL AS {}", column.trim()));
    columns.collect::<Vec<_>>().join(", ")
}

/// The one statement reading every published version of `execution` and then
/// every stored frame of it, newest first and earliest ingested first within
/// a revision, so the first outcome recorded there comes before any repeat. A
/// row of either table has none of the other's columns.
pub(crate) fn statement(execution: ExecutionId) -> BifrostQueryRequest {
    let execution = ObservationWindow::text(&execution.to_string());
    selecting(
        &format!("execution_id = {execution}"),
        "part, sequence DESC, at",
    )
}

/// The one statement reading every published version, as part 0, and every
/// stored frame, as part 1, of the executions `named`, in `order`.
fn selecting(named: &str, order: &str) -> BifrostQueryRequest {
    let lifecycle = "lifecycle_version, origin, status, accepted_revision, accepted_digest, \
         disposition, error_code, error_message, result_id, verdict, started_at, ended_at, \
         run_id, verifier_card_uid, workload_card_uid, group_id, binding_id, \
         subject_card_uid, subject_kind, subject_name";
    let frame = "kind, format, sequence, digest, predecessor_digest, facts, ordinal, frames";
    BifrostQueryRequest {
        sql: format!(
            "SELECT 0 AS part, execution_id, admission_at, input_digest, {lifecycle}, {}, \
             NULL AS {DATA}, NULL AS at \
             FROM bifrost.verification.{EXECUTIONS_TABLE} WHERE {named} \
             UNION ALL \
             SELECT 1 AS part, execution_id, admission_at, input_digest, {}, {frame}, {DATA}, \
             wyrd_ingested_at AS at \
             FROM bifrost.verification.{HISTORY_TABLE} WHERE {named} \
             ORDER BY {order}",
            absent(frame),
            absent(lifecycle),
        ),
        params: Vec::new(),
        deadline_ms: None,
        profile: false,
        row_limit: None,
    }
}

/// What an execution's lifecycle rows say of it.
#[derive(Default)]
struct Said {
    /// Its trusted parent, from the first row that proves one.
    parent: Option<CardPermissionScope>,
    /// Its origin, Run and summary, from the first valid row.
    about: Option<(InputOrigin, Option<RunId>, Summary)>,
    /// The history every row publishes.
    key: Option<HistoryKey>,
    /// Each distinct version seen.
    versions: Vec<Lifecycle>,
    /// Why no parent is proven, when a row names none or another one.
    unproven: Option<String>,
    /// Why the rows cannot be used, when one is malformed or contradicts
    /// another.
    contradicted: Option<&'static str>,
}

impl Said {
    /// Take lifecycle `row` of `batch`, which `rows` decodes for `tenant`.
    fn take(
        &mut self,
        tenant: DataTenantId,
        batch: &RecordBatch,
        rows: &LifecycleRows,
        row: usize,
    ) {
        match parent(batch, row) {
            Ok(Some(parent)) => {
                if *self.parent.get_or_insert_with(|| parent.clone()) != parent {
                    self.unproven = Some("its versions name different parents".to_owned());
                }
            }
            Ok(None) => self.unproven = Some("a version names no parent".to_owned()),
            Err(error) => self.unproven = Some(error.to_string()),
        }
        if let Some(about) = Self::about(batch, row) {
            let (origin, _, summary) = self.about.get_or_insert_with(|| about.clone());
            if *origin != about.0 {
                self.contradicted = Some("published versions name different origins");
            }
            if summary.verifier != about.2.verifier {
                self.contradicted = Some("published versions name different Verifiers");
            }
        } else {
            self.contradicted = Some("a published version has no valid summary");
        }
        let (Some(key), Some(version)) = (rows.key(tenant, row), rows.lifecycle(row)) else {
            self.contradicted = Some("a published version has no valid record");
            return;
        };
        if *self.key.get_or_insert(key) != key {
            self.contradicted = Some("published versions name different admissions");
        }
        if !self.versions.contains(&version) {
            self.versions.push(version);
        }
    }

    /// The origin, Run and summary lifecycle `row` of `batch` records; `None`
    /// when no writer could have stored them.
    fn about(batch: &RecordBatch, row: usize) -> Option<(InputOrigin, Option<RunId>, Summary)> {
        let text = |name| optional(batch, name, row).ok();
        let origin = InputOrigin::recorded(text("origin")??);
        let run_id = text("run_id")?.map(RunId::from_string);
        let verifier = CardUid::new(text("verifier_card_uid")??).ok()?;
        let owner = text("workload_card_uid")?.map(CardUid::new);
        let group_id = text("group_id")?.map(GroupId::new).transpose().ok()?;
        let summary = Summary {
            verifier: Some(verifier),
            owner: owner.transpose().ok()?,
            group_id,
            bound: text("binding_id")?.is_some(),
        };
        Some((origin, run_id, summary))
    }

    /// The execution's current version; `None` when none is published.
    ///
    /// # Errors
    /// Returns an integrity failure when the rows contradict each other.
    fn latest(&mut self) -> Result<Option<&Lifecycle>, StateError> {
        if let Some(reason) = self.contradicted {
            return Err(StateError::Corrupt(reason.to_owned()));
        }
        latest(&mut self.versions, |version| version)
            .map_err(|error| StateError::Corrupt(error.to_string()))
    }

    /// The published end and its history, unless there is none the rows
    /// agree on under one proven parent.
    fn end(&mut self) -> Option<(&CardPermissionScope, HistoryKey, Lifecycle)> {
        if self.unproven.is_some() {
            return None;
        }
        let ended = self.latest().ok()??;
        ended.terminal.as_ref()?;
        let ended = ended.clone();
        Some((self.parent.as_ref()?, self.key?, ended))
    }

    /// `lifecycle` with what else these rows say and the `history` it
    /// selects; `None` when they prove no parent.
    fn published(self, lifecycle: Lifecycle, history: Option<History>) -> Option<Published> {
        let parent = self.parent?;
        let (origin, run_id, summary) = self.about?;
        Some(Published {
            lifecycle,
            origin,
            run_id,
            summary,
            parent,
            history,
            delivery: None,
            undelivered: None,
        })
    }
}

/// Who answers for an execution, once its lifecycle rows are all read.
enum Answer {
    /// Its published end, whose parent is authorized.
    Ended(Box<Lifecycle>),
    /// Its queue row, whose Cards are authorized.
    Queued(Box<ExecutionStatus>),
    /// Nothing but what was published of it.
    Neither,
}

/// The one history a read folds.
struct Folding {
    /// Whose it is.
    key: HistoryKey,
    /// The pair that ends it.
    selected: Pointer,
    /// Follows it down from there and drops every other frame.
    reader: HistoryReader,
}

impl Folding {
    /// The history of `key` that `selected` ends, charged to `ledger`.
    ///
    /// # Errors
    /// Returns [`StateError::Busy`] when it does not fit.
    fn new(ledger: &ByteLedger, key: HistoryKey, selected: Pointer) -> Result<Self, StateError> {
        let reader = HistoryReader::new(ledger, &[(key, selected)])?;
        Ok(Self {
            key,
            selected,
            reader,
        })
    }

    /// The history, once every frame was read.
    ///
    /// # Errors
    /// Returns why it cannot be used.
    fn finish(self) -> Result<History, HistoryError> {
        let missing = HistoryError::Missing {
            revision: self.selected.revision,
        };
        let (_, history) = self.reader.finish().next().ok_or(missing)?;
        history
    }
}

/// What one read has taken so far.
struct Rows<'q, A, Q> {
    /// The tenant read.
    tenant: DataTenantId,
    /// The execution read.
    execution: ExecutionId,
    /// Charged for every frame before it is copied.
    ledger: &'q ByteLedger,
    /// Decides whether the recorded parent may be read.
    authorize: A,
    /// Reads and authorizes the queue row.
    queued: Q,
    /// What the lifecycle rows said.
    said: Said,
    /// Who answers, once the lifecycle rows ended.
    answer: Option<Answer>,
    /// The history the answer selects, when it selects one.
    folding: Option<Folding>,
    /// The delivery outcome the answer needs, until it is found.
    wanted: Option<OutcomeKey>,
    /// That outcome, as first recorded.
    delivery: Option<GithubDelivery>,
}

impl<'q, A, Q, F> Rows<'q, A, Q>
where
    A: Fn(&CardPermissionScope) -> Result<(), WyrdError>,
    Q: Fn() -> F,
    F: Future<Output = Result<Option<ExecutionStatus>, WyrdError>>,
{
    /// Nothing taken yet of `execution` of `tenant`.
    fn new(
        tenant: DataTenantId,
        execution: ExecutionId,
        ledger: &'q ByteLedger,
        authorize: A,
        queued: Q,
    ) -> Self {
        Self {
            tenant,
            execution,
            ledger,
            authorize,
            queued,
            said: Said::default(),
            answer: None,
            folding: None,
            wanted: None,
            delivery: None,
        }
    }

    /// Take the rows of `batch`, deciding who answers before its first frame.
    ///
    /// # Errors
    /// As [`PublishedReader::read`].
    async fn take(&mut self, batch: &RecordBatch) -> Result<(), WyrdError> {
        let versions = LifecycleRows::new(batch).map_err(|error| undecoded(&error))?;
        let frames = FrameRows::new(batch).map_err(|error| undecoded(&error))?;
        for row in 0..batch.num_rows() {
            if !frames.present(row) {
                self.said.take(self.tenant, batch, &versions, row);
                continue;
            }
            self.decide().await?;
            if let Some(Folding { key, reader, .. }) = &mut self.folding
                && let Some(frame) = frames.frame(*key, row)
            {
                reader.take(held(frame, self.ledger)?);
            }
            if let Some(outcome) = self
                .wanted
                .map(|wanted| wanted.recorded(&frames, row))
                .transpose()?
                .flatten()
            {
                self.wanted = None;
                self.delivery = Some(outcome.delivery);
            }
        }
        Ok(())
    }

    /// Decide who answers, on the first use, when every lifecycle row was
    /// taken: an authorized published end, or else the queue.
    ///
    /// # Errors
    /// Returns the refusal of either, and a retryable failure when the
    /// selected history does not fit in memory.
    async fn decide(&mut self) -> Result<(), WyrdError> {
        if self.answer.is_some() {
            return Ok(());
        }
        if let Some((parent, key, lifecycle)) = self.said.end() {
            (self.authorize)(parent)?;
            let selected = lifecycle.terminal.as_ref().and_then(|end| end.selected);
            self.wanted = Some(OutcomeKey::new(key, selected, lifecycle.status));
            self.folding = selected
                .map(|selected| Folding::new(self.ledger, key, selected))
                .transpose()?;
            self.answer = Some(Answer::Ended(Box::new(lifecycle)));
        } else if let Some(row) = (self.queued)().await? {
            self.answer(row)?;
        } else {
            self.answer = Some(Answer::Neither);
        }
        Ok(())
    }

    /// Let the queue row `row` answer: fold the history it selects and find
    /// the delivery outcome it needs.
    ///
    /// # Errors
    /// Returns a retryable failure when that history does not fit in memory.
    fn answer(&mut self, row: ExecutionStatus) -> Result<(), StateError> {
        self.wanted = Some(OutcomeKey::queued(self.tenant, self.execution, &row));
        self.folding = row
            .progress
            .map(|progress| {
                let (key, selected) = history::selected(self.tenant, self.execution, progress);
                Folding::new(self.ledger, key, selected)
            })
            .transpose()?;
        self.answer = Some(Answer::Queued(Box::new(row)));
        Ok(())
    }

    /// What was read, once the read ended cleanly.
    ///
    /// Only a winner's outcome leaves a published end: one its history
    /// selected before something else ended the execution stays private.
    ///
    /// # Errors
    /// As [`PublishedReader::read`].
    async fn finish(mut self) -> Result<Option<Found>, WyrdError> {
        self.decide().await?;
        let history = self.folding.take().map(Folding::finish);
        let mut history = history.transpose().map_err(StateError::from)?;
        let lifecycle = match self.answer.take() {
            Some(Answer::Ended(lifecycle)) => lifecycle,
            Some(Answer::Queued(row)) => {
                let history = history.map(Box::new);
                let delivery = self.delivery;
                return Ok(Some(Found::Queued {
                    row,
                    history,
                    delivery,
                }));
            }
            Some(Answer::Neither) | None => return self.alone(),
        };
        if let Some(history) = &mut history {
            let won = match &lifecycle.terminal {
                Some(Terminal {
                    disposition: Disposition::Won(won),
                    ..
                }) => Some(won.result_id),
                _ => None,
            };
            let decided = history.state.terminal.as_ref().map(|end| end.result_id);
            if won.is_none() {
                history.state.terminal = None;
            } else if won != decided {
                return Err(corrupt(
                    "the published result is not the one its history holds",
                ));
            }
        }
        let published = self.said.published(*lifecycle, history);
        let mut published = published.ok_or_else(|| corrupt("a published end names no parent"))?;
        published.delivery = self.delivery;
        published.undelivered = self.wanted;
        Ok(Some(Found::Published(Box::new(published))))
    }

    /// The execution as published when no queue row answers for it, once its
    /// recorded parent is authorized; `None` when nothing of it is published.
    /// Records that prove no parent are logged and `None` too, so no caller
    /// can tell them from an unknown execution.
    ///
    /// # Errors
    /// Returns the refusal of the parent, and
    /// `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the published
    /// versions contradict each other.
    fn alone(mut self) -> Result<Option<Found>, WyrdError> {
        if let Some(reason) = &self.said.unproven {
            tracing::warn!(execution_id = %self.execution, reason, "a published execution proves no parent");
            return Ok(None);
        }
        let Some(parent) = &self.said.parent else {
            return Ok(None);
        };
        (self.authorize)(parent)?;
        let Some(lifecycle) = self.said.latest()?.cloned() else {
            return Ok(None);
        };
        let published = self.said.published(lifecycle, None);
        Ok(published.map(|published| Found::Published(Box::new(published))))
    }
}

/// The integrity failure of published records that contradict each other,
/// logged with its `reason` and answered as unavailable.
fn corrupt(reason: &str) -> WyrdError {
    StateError::Corrupt(reason.to_owned()).into()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Arc;

    use arrow::array::{ArrayRef, LargeBinaryArray, StringArray};
    use wyrd_spec::ids::VerificationResultId;

    use super::*;

    /// Every column of [`statement`] but the payload, as one row fills it.
    pub(super) type Row = Vec<(&'static str, Option<String>)>;

    /// The row of a direct winner.
    ///
    /// # Panics
    /// Panics when a value does not serialize.
    pub(super) fn winner(execution: ExecutionId) -> Row {
        let text = |value: &str| Some(value.to_owned());
        let epoch = || text("1970-01-01T00:00:00Z");
        vec![
            ("execution_id", Some(execution.to_string())),
            ("admission_at", epoch()),
            ("input_digest", Some("02".repeat(32))),
            ("lifecycle_version", text("1")),
            ("origin", text("direct")),
            ("status", text("completed")),
            ("accepted_revision", text("1")),
            ("accepted_digest", Some("01".repeat(32))),
            ("disposition", text("result")),
            ("error_code", None),
            ("error_message", None),
            (
                "result_id",
                Some(VerificationResultId::new_v7().to_string()),
            ),
            ("verdict", text("passed")),
            ("started_at", epoch()),
            ("ended_at", epoch()),
            ("run_id", None),
            ("verifier_card_uid", Some(uuid::Uuid::now_v7().to_string())),
            ("workload_card_uid", None),
            ("group_id", None),
            ("binding_id", None),
            ("subject_card_uid", Some(uuid::Uuid::now_v7().to_string())),
            ("subject_kind", text("Service")),
            ("subject_name", text("published")),
            ("kind", None),
            ("format", None),
            ("sequence", None),
            ("digest", None),
            ("predecessor_digest", None),
            ("facts", None),
            ("ordinal", None),
            ("frames", None),
        ]
    }

    /// `row` with `column` holding `value`.
    ///
    /// # Panics
    /// Panics when there is no such column.
    pub(super) fn with(mut row: Row, column: &str, value: Option<&str>) -> Row {
        let at = row.iter().position(|(name, _)| *name == column);
        row[at.expect("a column of the statement")].1 = value.map(str::to_owned);
        row
    }

    /// `rows` as one batch of the statement, each beside its payload.
    ///
    /// # Panics
    /// Panics when there are none or they do not make a batch.
    pub(super) fn batch(rows: &[(Row, Option<Vec<u8>>)]) -> RecordBatch {
        let columns = rows[0].0.iter().enumerate().map(|(at, (name, _))| {
            let values = rows.iter().map(|(row, _)| row[at].1.clone());
            (*name, Arc::new(values.collect::<StringArray>()) as ArrayRef)
        });
        let payloads = rows.iter().map(|(_, payload)| payload.as_deref());
        let payloads = Arc::new(payloads.collect::<LargeBinaryArray>()) as ArrayRef;
        RecordBatch::try_from_iter(columns.chain([(DATA, payloads)])).expect("one batch")
    }

    /// What a reader allowed every parent, as an administrator is, finds in
    /// the published `rows` of `execution`, which the queue does not know, and
    /// how often it was asked about a parent and the queue about a row.
    ///
    /// # Panics
    /// Panics when the rows do not make a batch.
    async fn found(
        execution: ExecutionId,
        rows: &[Row],
    ) -> (Result<Option<Found>, WyrdError>, [usize; 2]) {
        let ledger = ByteLedger::new(u64::MAX);
        let (parents, queue) = (Cell::new(0), Cell::new(0));
        let mut read = Rows::new(
            DataTenantId::new_v7(),
            execution,
            &ledger,
            |_: &CardPermissionScope| {
                parents.set(parents.get() + 1);
                Ok(())
            },
            || {
                queue.set(queue.get() + 1);
                std::future::ready(Ok(None))
            },
        );
        if !rows.is_empty() {
            let rows: Vec<_> = rows.iter().map(|row| (row.clone(), None)).collect();
            let taken = read.take(&batch(&rows)).await;
            taken.expect("no lifecycle row is refused as it is taken");
        }
        let found = read.finish().await;
        (found, [parents.get(), queue.get()])
    }

    /// A published winner none of whose selected frames is visible, as when a
    /// direct outcome was lost but its summary was not, is unavailable, never
    /// served without its detail.
    ///
    /// # Panics
    /// Panics when it is served or refused as anything else.
    #[tokio::test]
    async fn a_winner_without_its_history_is_unavailable() {
        let execution = ExecutionId::new_v7();
        let (found, asked) = found(execution, &[winner(execution)]).await;
        let refused = found.err().expect("no detail, no answer");
        assert_eq!(refused.code(), "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE");
        assert_eq!(asked, [1, 0], "its proven parent alone is asked about");
    }

    /// A published execution whose parent is missing, malformed or not the
    /// same in every version is what an execution nobody recorded is, even to
    /// an administrator, who is never asked about it. One that contradicts
    /// itself under a proven parent is unavailable instead.
    ///
    /// # Panics
    /// Panics when a reader could tell it from an unknown execution, or a
    /// contradiction is hidden or served.
    #[tokio::test]
    async fn an_unprovable_parent_is_an_unknown_execution() {
        let execution = ExecutionId::new_v7();
        let row = winner(execution);
        let other = uuid::Uuid::now_v7().to_string();
        let later = with(row.clone(), "lifecycle_version", Some("2"));
        for rows in [
            vec![],
            vec![with(row.clone(), "subject_kind", None)],
            vec![with(row.clone(), "subject_name", None)],
            vec![with(row.clone(), "subject_card_uid", None)],
            vec![with(row.clone(), "subject_kind", Some("Nothing"))],
            vec![with(row.clone(), "subject_name", Some("Not A Name"))],
            vec![with(row.clone(), "subject_card_uid", Some("not-a-uid"))],
            vec![
                row.clone(),
                with(row.clone(), "subject_card_uid", Some(&other)),
            ],
        ] {
            let (read, asked) = found(execution, &rows).await;
            assert!(matches!(read, Ok(None)), "{rows:?}");
            assert_eq!(asked, [0, 1], "{rows:?}");
        }

        let (read, _) = found(execution, &[row, later]).await;
        assert_eq!(
            read.err().expect("two ends are refused").code(),
            "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"
        );
    }

    /// Only the published end of queued work settles a cancellation whose
    /// queue row is gone: not a direct call's, however it ended, and not a
    /// queued version that records no end. Versions that disagree on the
    /// origin or the Verifier, or that hold an invalid summary, are
    /// unavailable, whichever is read first, so a direct call never passes for
    /// queued work and one Verifier's grant never settles another's.
    ///
    /// # Panics
    /// Panics when another record settles, a queued end does not, or
    /// conflicting or invalid summaries are served.
    #[tokio::test]
    async fn only_a_queued_end_settles_without_its_queue_row() {
        let execution = ExecutionId::new_v7();
        // Cancelled before its input was activated.
        let mut ended = winner(execution);
        for (column, value) in [
            ("origin", Some("submitted")),
            ("status", Some("cancelled")),
            ("input_digest", None),
            ("accepted_revision", None),
            ("accepted_digest", None),
            ("disposition", Some("error")),
            ("error_code", Some("cancelled")),
            ("error_message", Some("the execution was cancelled")),
            ("result_id", None),
            ("verdict", None),
            ("started_at", None),
        ] {
            ended = with(ended, column, value);
        }
        let direct = with(ended.clone(), "origin", Some("direct"));
        let mut open = with(ended.clone(), "status", Some("running"));
        for column in ["disposition", "error_code", "error_message", "ended_at"] {
            open = with(open, column, None);
        }
        for (row, settled) in [
            (&ended, Some(VerificationExecutionStatus::Cancelled)),
            (&direct, None),
            (&open, None),
        ] {
            let (read, _) = found(execution, std::slice::from_ref(row)).await;
            let Ok(Some(Found::Published(published))) = read else {
                panic!("not served as published: {row:?}");
            };
            assert_eq!(published.settled(), settled, "{row:?}");
        }

        let later = with(ended, "lifecycle_version", Some("2"));
        let (read, _) = found(execution, &[open.clone(), later.clone()]).await;
        assert!(
            matches!(read, Ok(Some(Found::Published(ended))) if ended.settled().is_some()),
            "an earlier version of the same origin and Verifier changes nothing"
        );
        let other = uuid::Uuid::now_v7().to_string();
        for (column, value) in [
            ("origin", "direct"),
            ("verifier_card_uid", other.as_str()),
            ("verifier_card_uid", "not-a-uid"),
        ] {
            let earlier = with(open.clone(), column, Some(value));
            for rows in [[earlier.clone(), later.clone()], [later.clone(), earlier]] {
                let (read, _) = found(execution, &rows).await;
                let refused = read.err().unwrap_or_else(|| panic!("served: {rows:?}"));
                assert_eq!(refused.code(), "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE");
            }
        }
    }
}
