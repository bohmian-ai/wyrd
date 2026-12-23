//! Arrow payloads for one Verifier execution: pure mapping, no transport.
//!
//! [`ResultPayloadBuilder`] maps one engine [`ExecutedOutcome`] onto the
//! authored schemas of `bifrost.verification.execution_outputs` (its
//! requirements and steps) and `bifrost.verification.results` (its
//! payload-free summary), and the execution's [`InputRecord`] onto
//! `bifrost.verification.execution_inputs`, taken from the tables' own
//! declarations so the payload can never drift from the registered contract.
//! Each fact is stored once: inputs only in the inputs record, judgment
//! detail only in the output record. Every batch also
//! carries the three correlation columns Scribe admits from a row-attributed
//! payload: `workload_card_uid` (the binding owner), `subject_card_uid` (the
//! Card verified; the Verifier is the authored `verifier_card_uid`), and
//! `run_id` (the application Run judged, null when none, as for scheduled
//! drift).

use std::any::TypeId;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock};

use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::error::ArrowError;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Error as JsonError;
use vala_bifrost_redux::tables::DomainTable;
use vala_bifrost_redux::tables::staged::{Cell, StagedRow};
use vala_bifrost_redux::tables::verification::{
    ACTIVATION, ExecutionEventsTable, ExecutionInputsTable, ExecutionOutputsTable, INPUTS, OUTPUT,
    ResultsTable, VALUE,
};
use wyrd_queue::variant::EncodedVariant;
use wyrd_runtime::request_context::AcceptedAuthority;
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::card::agent::ExecutionRoute;
use wyrd_spec::ids::{BindingId, CardUid, ExecutionId, GroupId, SlotName, VerificationResultId};
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::vala::managed_columns::{
    DEPLOYMENT_ENVIRONMENT, RUN_ID, SERVICE_NAME, SERVICE_VERSION, SUBJECT_CARD_UID, SUBJECT_KIND,
    SUBJECT_NAME, SUBJECT_VERSION, WORKLOAD_CARD_UID,
};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, ExecutedRequirement, InputDeclaration, PullRequestActivation,
    RequirementHistoryEntry, StepResult,
};
use wyrd_spec::verification::{DriftWindow, FrozenTarget, VerificationVerdict};
use wyrd_sql::queries::verifier_executions::Submission;

use super::inputs::{GroupSelector, InputOrigin, ScheduleSelector};

/// Why an outcome could not be mapped to result batches.
///
/// Every variant is a defect of the outcome, not of the transport, so the
/// runner settles it `errored` rather than retrying.
#[derive(Debug, thiserror::Error)]
pub enum ResultPayloadError {
    /// An outcome value could not be encoded as canonical JSON.
    #[error("result JSON encoding failed")]
    Json(#[from] JsonError),
    /// An outcome value exceeds a Variant limit and cannot be stored.
    #[error("result Variant value refused")]
    Variant(#[from] BifrostError),
    /// The mapped values did not fill the table's schema.
    #[error("result row assembly failed")]
    Arrow(#[from] ArrowError),
    /// The authored columns do not name each table field exactly once.
    ///
    /// Raised before assembly when an authored column is absent from, repeated
    /// against, or unknown to the destination table's declared fields.
    #[error("result column {column} is {problem}")]
    ColumnMismatch {
        /// The offending column name.
        column: String,
        /// `missing`, `duplicate`, or `unexpected`.
        problem: &'static str,
    },
}

/// One authored result value: the table field name it fills and its value.
///
/// The name, not the position, binds the value to the destination table's
/// field, so a reordered table declaration cannot relabel evidence.
type NamedColumn = (&'static str, Cell);

/// The one schema every row of each result table shares, the table's fields
/// followed by the [`CORRELATION`] columns, and the table's fully qualified
/// name, keyed by its table type.
///
/// Each result row is staged on its own until the Scribe outbox builds a
/// slice of them into one batch, so one shared schema lets the outbox group
/// rows by pointer and spares every row its own field allocations.
static SCHEMAS: LazyLock<[(TypeId, String, SchemaRef); 4]> = LazyLock::new(|| {
    /// `T`'s name and fields followed by the correlation columns, keyed by `T`.
    fn schema<T: DomainTable + 'static>() -> (TypeId, String, SchemaRef) {
        let mut fields = T::arrow_fields();
        fields.extend(CORRELATION.map(|name| Field::new(name, DataType::Utf8, true)));
        (
            TypeId::of::<T>(),
            format!("bifrost.{}.{}", T::NAMESPACE, T::NAME),
            Arc::new(Schema::new(fields)),
        )
    }
    [
        schema::<ResultsTable>(),
        schema::<ExecutionOutputsTable>(),
        schema::<ExecutionInputsTable>(),
        schema::<ExecutionEventsTable>(),
    ]
});

/// The schema every execution state revision's row fills.
///
/// # Panics
/// Panics only if [`SCHEMAS`] lacked the execution events table, which its
/// construction rules out.
pub(crate) fn checkpoint_schema() -> &'static SchemaRef {
    &SCHEMAS
        .iter()
        .find(|(table, _, _)| *table == TypeId::of::<ExecutionEventsTable>())
        .expect("every result table has a shared schema")
        .2
}

/// The correlation columns every result row carries after its table's
/// fields, in this order.
const CORRELATION: [&str; 3] = [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID];

/// One staged result row and the table it is written to.
#[derive(Debug, Clone)]
pub struct ResultRow {
    /// Fully qualified destination table, such as `bifrost.verification.results`.
    pub table: &'static str,
    /// The row's values, including the correlation columns.
    pub row: StagedRow,
}

impl ResultRow {
    /// Memory this row holds while it is staged, as
    /// [`StagedRow::owned_bytes`].
    #[must_use]
    pub fn owned_bytes(&self) -> usize {
        self.row.owned_bytes()
    }
}

/// Every row of one result, in required write order.
///
/// The output record precedes the summary. Built once and staged on the
/// Scribe outbox, which resends identical rows on every retry.
#[derive(Debug, Clone)]
pub struct ResultPayload {
    /// The result identity every row carries.
    result_id: VerificationResultId,
    /// The overall verdict the summary records.
    verdict: VerificationVerdict,
    /// The output record, then the summary.
    rows: Vec<ResultRow>,
    /// Registered rule occurrences indexed after Scribe acknowledges the result.
    history: Vec<RequirementHistoryEntry>,
}

impl ResultPayload {
    /// The exact registered occurrences in this result.
    #[must_use]
    pub fn history(&self) -> &[RequirementHistoryEntry] {
        &self.history
    }
    /// Estimate the owned history memory charged to the Scribe outbox.
    /// Count serialized bytes without allocating a second copy of free text.
    #[must_use]
    pub fn history_weight(&self) -> usize {
        struct ByteCount(usize);
        impl std::io::Write for ByteCount {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.saturating_add(bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        if self.history.is_empty() {
            return 0;
        }
        let mut count = ByteCount(0);
        if serde_json::to_writer(&mut count, &self.history).is_err() {
            return usize::MAX;
        }
        count.0.saturating_mul(2).saturating_add(
            self.history
                .len()
                .saturating_mul(std::mem::size_of::<RequirementHistoryEntry>()),
        )
    }

    /// The result identity the execution completes with.
    #[must_use]
    pub fn result_id(&self) -> VerificationResultId {
        self.result_id
    }

    /// The overall verdict of this result.
    #[must_use]
    pub fn verdict(&self) -> VerificationVerdict {
        self.verdict
    }

    /// Every row in write order: the output, then the summary.
    #[must_use]
    pub fn rows(&self) -> &[ResultRow] {
        &self.rows
    }
}

/// The stored `output` Variant: an [`ExecutedOutcome`]'s requirements and
/// steps, and the evidence the execution itself added, without the verdict
/// the summary records or the declared evidence the execution's input
/// record stores.
#[derive(Serialize)]
struct StoredOutput<'a> {
    /// Registered checks require current source authorization on inspection.
    /// Ordinary output records retain their existing wire shape.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    registered_requirements: bool,
    /// Every requirement, step requirements included.
    requirements: &'a [ExecutedRequirement],
    /// Every step in plan order.
    steps: &'a [StepResult],
    /// The exact original behind each slot the engine added while it ran
    /// and no Verifier declares: an `attachment_<n>` file a workspace
    /// selection mounted and a `consumed_<n>` file an Agent opened, so a
    /// recorded citation of either resolves from the record alone. Absent
    /// when the execution added none.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    evidence: &'a BTreeMap<SlotName, InputDeclaration>,
}

/// The accepted request context of a submitted execution, recorded as its
/// inputs row's `activation` Variant.
#[derive(Serialize)]
struct Activation<'a> {
    /// Per-task Agent route overrides the submission carried.
    route_overrides: &'a BTreeMap<TaskId, ExecutionRoute>,
    /// The submission's `Idempotency-Key`, when it carried one.
    idempotency_key: Option<&'a str>,
    /// Hex SHA-256 of the canonical request, when keyed.
    request_sha256: Option<String>,
    /// The submitting caller's verified effective authority.
    authority: &'a AcceptedAuthority,
}

/// What one execution's input record holds, by origin.
#[derive(Debug, Clone, Copy)]
pub enum InputRecord<'r> {
    /// A direct execution's supplied declarations; it never queues work.
    Direct(&'r BTreeMap<SlotName, InputDeclaration>),
    /// A queued submission: its declarations and accepted activation
    /// context, queued once Scribe acknowledges the record.
    Submitted(&'r Submission),
    /// A group execution's settled selection.
    Group(&'r GroupSelector),
    /// A scheduled drift execution's frozen observation selection.
    Schedule(&'r ScheduleSelector),
    /// A pull-request execution's frozen repository, PR, base and head pins.
    PullRequest(&'r PullRequestActivation),
}

/// The identities of the execution a result belongs to.
///
/// A borrowed view of the fields result rows record, separated from the
/// lease so the mapping can be exercised without a claim.
#[derive(Debug, Clone, Copy)]
pub struct ResultRun<'a> {
    /// The Verifier execution, recorded as `execution_id`. It correlates
    /// result rows with their execution; each built payload mints its own
    /// result identity.
    pub execution_id: ExecutionId,
    /// The application Run judged, stored as the managed `run_id`; `None`
    /// when there is none, as for scheduled drift.
    pub run_id: Option<&'a RunId>,
    /// Exact Verifier Card version used.
    pub verifier_version: &'a str,
    /// The Card verified, stored as the managed `subject_card_uid`.
    pub card_uid: &'a CardUid,
    /// That Card's exact registered scope, stored as `subject_kind` and
    /// `subject_name` so a record proves its execution's read parent with
    /// no queue row or Card read; `None` leaves both null.
    pub subject: Option<&'a CardPermissionScope>,
    /// Owner Service, stored as the managed `workload_card_uid`: the binding
    /// owner for binding-created work, else the authenticated caller's owner
    /// Service; `None` when neither is known.
    pub owner_card_uid: Option<&'a CardUid>,
    /// Caller group the execution belongs to; `None` when ungrouped.
    pub group_id: Option<&'a GroupId>,
    /// Deployment environment tag the execution was accepted with, stored
    /// unchanged as every row's `deployment_environment`; `None` when it
    /// carried none.
    pub deployment_environment: Option<&'a str>,
    /// Binding; `None` for an execution with no binding.
    pub binding_id: Option<BindingId>,
    /// Frozen Trigger; `None` for an execution with no binding.
    pub trigger: Option<&'a FrozenTarget>,
    /// The scheduled sample window; `None` for Run evidence.
    pub window: Option<&'a DriftWindow>,
}

/// Maps one completed execution's outcome onto its result rows.
///
/// Owns the identities every row repeats — result, execution, Verifier,
/// subject, owner, binding — plus the execution interval, so each table
/// mapping reads them from one place.
#[derive(Debug, Clone, Copy)]
pub struct ResultPayloadBuilder<'a> {
    /// The execution whose identities the rows record.
    run: ResultRun<'a>,
    /// The Verifier's UID, recorded as `verifier_card_uid`.
    verifier_uid: &'a CardUid,
    /// Verifier execution start.
    started_at: DateTime<Utc>,
    /// Verifier execution end.
    ended_at: DateTime<Utc>,
}

impl<'a> ResultPayloadBuilder<'a> {
    /// Build a mapper for the one result of `run`.
    #[must_use]
    pub fn new(
        run: ResultRun<'a>,
        verifier_uid: &'a CardUid,
        started_at: DateTime<Utc>,
        ended_at: DateTime<Utc>,
    ) -> Self {
        Self {
            run,
            verifier_uid,
            started_at,
            ended_at,
        }
    }

    /// Map `outcome` to its ordered rows under a newly minted result
    /// identity.
    ///
    /// Each call produces a distinct [`VerificationResultId`], carried by
    /// every row of the payload, so two attempts of one execution never share
    /// a result identity; the execution correlates them through
    /// `execution_id`. Retrying the staged payload resends the same rows and
    /// identity. The one `execution_outputs` row stores the requirements,
    /// steps, and `outcome.evidence` as its `output` Variant, before the one
    /// payload-free `results` row recording the overall verdict. The writer
    /// has already moved the declared evidence its input record owns out of
    /// `outcome.evidence`, leaving the slots the engine added.
    ///
    /// # Errors
    /// Returns [`ResultPayloadError::ColumnMismatch`] when authored columns
    /// do not name each table field exactly once,
    /// [`ResultPayloadError::Variant`] when the outcome exceeds a Variant
    /// limit, and a JSON or Arrow error when encoding fails.
    pub fn build(&self, outcome: &ExecutedOutcome) -> Result<ResultPayload, ResultPayloadError> {
        self.build_as(VerificationResultId::new_v7(), outcome)
    }

    /// Map `outcome` to its ordered rows under `result_id`, the identity an
    /// execution's state already selected, so delivering a selected outcome
    /// again writes the same result.
    ///
    /// # Errors
    /// As [`Self::build`].
    pub fn build_as(
        &self,
        result_id: VerificationResultId,
        outcome: &ExecutedOutcome,
    ) -> Result<ResultPayload, ResultPayloadError> {
        let registered_requirements = outcome
            .requirements
            .iter()
            .any(|item| item.result.lineage.is_some());
        let public_output = registered_requirements
            .then(|| crate::components::cards::requirements::retained_output(outcome));
        let public_output = public_output.as_ref().unwrap_or(outcome);
        let output = StoredOutput {
            registered_requirements,
            requirements: &public_output.requirements,
            steps: &public_output.steps,
            evidence: &public_output.evidence,
        };
        let rows = vec![
            self.finish::<ExecutionOutputsTable>(vec![
                ("result_id", Cell::text(Some(result_id.to_string()))),
                (
                    "execution_id",
                    Cell::text(Some(self.run.execution_id.to_string())),
                ),
                ("ended_at", time(Some(self.ended_at))),
                (OUTPUT, variant(OUTPUT, Some(&output))?),
            ])?,
            self.finish::<ResultsTable>(self.summary(result_id, outcome)?)?,
        ];
        Ok(ResultPayload {
            result_id,
            verdict: outcome.verdict,
            rows,
            history: outcome
                .requirements
                .iter()
                .filter_map(|item| {
                    let result = &item.result;
                    result
                        .lineage
                        .clone()
                        .map(|lineage| RequirementHistoryEntry {
                            result_id,
                            id: result.id.clone(),
                            step: result.step.clone(),
                            item_index: result.item_index,
                            iteration_index: result.iteration_index,
                            lineage,
                            outcome: result.outcome,
                            reason: result.reason.clone(),
                            evidence_slots: result
                                .citations
                                .iter()
                                .map(|citation| citation.slot.clone())
                                .collect(),
                        })
                })
                .collect(),
        })
    }

    /// Author the named columns of the one `bifrost.verification.results` row
    /// identified by `result_id`: identities, verdict, and timing, with no
    /// payload.
    ///
    /// # Errors
    /// Returns a JSON error when the Trigger cannot be encoded.
    fn summary(
        &self,
        result_id: VerificationResultId,
        outcome: &ExecutedOutcome,
    ) -> Result<Vec<NamedColumn>, ResultPayloadError> {
        let trigger = self.run.trigger.map(canonical_json).transpose()?;
        let verdict: &'static str = outcome.verdict.into();
        let window = self.run.window;
        Ok(vec![
            ("result_id", Cell::text(Some(result_id.to_string()))),
            (
                "execution_id",
                Cell::text(Some(self.run.execution_id.to_string())),
            ),
            ("execution_status", Cell::text(Some("completed"))),
            ("verdict", Cell::text(Some(verdict))),
            (
                "verifier_version",
                Cell::text(Some(self.run.verifier_version)),
            ),
            (
                "verifier_card_uid",
                Cell::text(Some(self.verifier_uid.as_str())),
            ),
            ("binding_id", Cell::text(self.binding())),
            ("group_id", Cell::text(self.group())),
            ("trigger_identity", Cell::text(trigger)),
            ("window_start", time(window.map(|window| window.start))),
            ("window_end", time(window.map(|window| window.end))),
            ("started_at", time(Some(self.started_at))),
            ("ended_at", time(Some(self.ended_at))),
        ])
    }

    /// Map the execution's `record` to its one
    /// `bifrost.verification.execution_inputs` row, recorded at `started_at`.
    ///
    /// The row's `origin` names the record kind and its `inputs` Variant holds
    /// the supplied declarations, the selector, or the PR pins. Every queued
    /// origin, submitted, group, schedule, or pull request, marks the row `queue_execution`; a
    /// direct row never queues work. Only a submission records its accepted
    /// request context — route overrides, idempotency key and request
    /// digest, and the accepted authority — as the `activation` Variant.
    ///
    /// # Errors
    /// Returns a Variant error when the inputs or activation cannot be
    /// encoded, and the [`Self::finish`] errors.
    pub fn inputs(&self, record: InputRecord<'_>) -> Result<ResultRow, ResultPayloadError> {
        /// The `inputs` Variant cell of `value`.
        fn encoded<T: Serialize>(value: &T) -> Result<Cell, ResultPayloadError> {
            variant(INPUTS, Some(value))
        }
        let (origin, inputs, submission) = match record {
            InputRecord::Direct(inputs) => (InputOrigin::Direct, encoded(inputs)?, None),
            InputRecord::Submitted(submission) => (
                InputOrigin::Submitted,
                encoded(&submission.request.inputs)?,
                Some(submission),
            ),
            InputRecord::Group(selector) => (InputOrigin::Group, encoded(selector)?, None),
            InputRecord::Schedule(selector) => (InputOrigin::Schedule, encoded(selector)?, None),
            InputRecord::PullRequest(pins) => (InputOrigin::PullRequest, encoded(pins)?, None),
        };
        let activation = submission.map(|submission| Activation {
            route_overrides: &submission.request.execution_route_overrides,
            idempotency_key: submission.key.as_ref().map(|key| key.key.as_str()),
            request_sha256: submission
                .key
                .as_ref()
                .map(|key| hex::encode(key.request_sha256)),
            authority: &submission.authority,
        });
        self.finish::<ExecutionInputsTable>(vec![
            (
                "execution_id",
                Cell::text(Some(self.run.execution_id.to_string())),
            ),
            (
                "verifier_card_uid",
                Cell::text(Some(self.verifier_uid.as_str())),
            ),
            ("binding_id", Cell::text(self.binding())),
            ("group_id", Cell::text(self.group())),
            ("origin", Cell::text(Some(origin.as_str()))),
            ("queue_execution", Cell::Flag(origin != InputOrigin::Direct)),
            (INPUTS, inputs),
            (ACTIVATION, variant(ACTIVATION, activation.as_ref())?),
            ("recorded_at", time(Some(self.started_at))),
        ])
    }

    /// One accepted revision of an execution's recoverable state as its
    /// `bifrost.verification.execution_events` row: `sequence` is the
    /// revision, `status` is `terminal` once an outcome is selected and
    /// `running` before, and the value is the complete `state`. The row
    /// carries the run's shared dimensions and correlation columns.
    ///
    /// # Errors
    /// Returns a Variant error when the state cannot be encoded, and the
    /// [`Self::finish`] errors.
    pub fn checkpoint(
        &self,
        revision: i64,
        terminal: bool,
        state: &serde_json::Value,
    ) -> Result<ResultRow, ResultPayloadError> {
        let none = || Cell::text(None::<&str>);
        self.finish::<ExecutionEventsTable>(vec![
            (
                "event_id",
                Cell::text(Some(uuid::Uuid::now_v7().to_string())),
            ),
            (
                "execution_id",
                Cell::text(Some(self.run.execution_id.to_string())),
            ),
            ("sequence", Cell::Int(Some(revision))),
            ("event", Cell::text(Some("checkpoint"))),
            (
                "status",
                Cell::text(Some(if terminal { "terminal" } else { "running" })),
            ),
            (
                "verifier_card_uid",
                Cell::text(Some(self.verifier_uid.as_str())),
            ),
            ("step_id", none()),
            ("item_index", Cell::Int(None)),
            ("iteration_index", Cell::Int(None)),
            ("attempt", Cell::Int(None)),
            ("publication_name", none()),
            ("publication_kind", none()),
            ("size_bytes", Cell::Int(None)),
            ("file_count", Cell::Int(None)),
            ("sha256", none()),
            ("reason", none()),
            (VALUE, variant(VALUE, Some(state))?),
            ("occurred_at", time(Some(Utc::now()))),
        ])
    }

    /// Assemble table `T`'s row from its named authored values.
    ///
    /// `T::arrow_fields()` is the only schema authority: the values are
    /// ordered by its field names (see [`Self::assemble`]) under `T`'s shared
    /// schema in [`SCHEMAS`], and the row is addressed to the table's fully
    /// qualified name.
    ///
    /// # Errors
    /// Returns [`ResultPayloadError::ColumnMismatch`] when the values do not
    /// name each field exactly once, or an Arrow error when a value does not
    /// match its field.
    ///
    /// # Panics
    /// Panics when `T` is not one of the result tables [`SCHEMAS`] holds,
    /// which every caller in this module rules out.
    fn finish<T: DomainTable + 'static>(
        &self,
        columns: Vec<NamedColumn>,
    ) -> Result<ResultRow, ResultPayloadError> {
        let (_, table, schema) = SCHEMAS
            .iter()
            .find(|(table, _, _)| *table == TypeId::of::<T>())
            .expect("every result table has a shared schema");
        Ok(ResultRow {
            table,
            row: self.assemble(Arc::clone(schema), columns)?,
        })
    }

    /// Order named values by `schema`'s table fields, then append the
    /// correlation values.
    ///
    /// `schema` is a table's fields followed by the [`CORRELATION`] columns.
    /// Every authored value must fill exactly one table field by name; the
    /// values are placed in field order, never in authoring order, so a
    /// reordered declaration keeps each value under its own name. The shared
    /// dimensions and correlation columns carry the run's context.
    ///
    /// # Errors
    /// Returns [`ResultPayloadError::ColumnMismatch`] with problem
    /// `duplicate` when a name is authored twice, `missing` when a field has
    /// no value, or `unexpected` when a value names no field; returns an
    /// Arrow error when a value does not match its field's type.
    fn assemble(
        &self,
        schema: SchemaRef,
        columns: Vec<NamedColumn>,
    ) -> Result<StagedRow, ResultPayloadError> {
        let mut named: HashMap<&'static str, Cell> = HashMap::with_capacity(columns.len());
        for (name, cell) in columns {
            if named.insert(name, cell).is_some() {
                return Err(ResultPayloadError::ColumnMismatch {
                    column: name.to_owned(),
                    problem: "duplicate",
                });
            }
        }
        let subject_kind = self
            .run
            .subject
            .and_then(|subject| serde_json::to_value(subject.kind()).ok())
            .and_then(|kind| kind.as_str().map(str::to_owned));
        named.extend(
            [
                (SERVICE_NAME, None),
                (SERVICE_VERSION, None),
                (DEPLOYMENT_ENVIRONMENT, self.run.deployment_environment),
                (SUBJECT_KIND, subject_kind.as_deref()),
                (
                    SUBJECT_NAME,
                    self.run.subject.map(|subject| subject.name().as_str()),
                ),
                (SUBJECT_VERSION, None),
            ]
            .map(|(name, value)| (name, Cell::text(value))),
        );
        let fields = schema.fields();
        let mut cells = Vec::with_capacity(fields.len());
        for field in &fields[..fields.len().saturating_sub(CORRELATION.len())] {
            let cell = named.remove(field.name().as_str()).ok_or_else(|| {
                ResultPayloadError::ColumnMismatch {
                    column: field.name().clone(),
                    problem: "missing",
                }
            })?;
            cells.push(cell);
        }
        if let Some(name) = named.into_keys().next() {
            return Err(ResultPayloadError::ColumnMismatch {
                column: name.to_owned(),
                problem: "unexpected",
            });
        }
        cells.extend([
            Cell::text(self.owner()),
            Cell::text(Some(self.run.card_uid.as_str())),
            Cell::text(self.run.run_id.map(RunId::as_str)),
        ]);
        Ok(StagedRow::new(schema, cells)?)
    }

    /// The binding owner Card UID, null for an execution with no binding.
    fn owner(&self) -> Option<String> {
        self.run.owner_card_uid.map(ToString::to_string)
    }

    /// The binding identity, null for an execution with no binding.
    fn binding(&self) -> Option<String> {
        self.run.binding_id.map(|binding| binding.to_string())
    }

    /// The caller group, null for an ungrouped execution.
    fn group(&self) -> Option<&str> {
        self.run.group_id.map(GroupId::as_str)
    }
}

/// Encode `value` as canonical (RFC 8785) JSON.
///
/// Routes through [`serde_json::Value`] first so a non-finite float, which
/// canonical JSON cannot represent, becomes `null` instead of failing.
///
/// # Errors
/// Returns the JSON error when `value` cannot be serialized.
fn canonical_json<T: Serialize>(value: &T) -> Result<String, JsonError> {
    serde_jcs::to_string(&serde_json::to_value(value)?)
}

/// The Variant cell of `value`, encoded and validated now, named `field` in
/// a refusal.
///
/// # Errors
/// Returns [`ResultPayloadError::Variant`] when `value` exceeds a Variant
/// limit.
fn variant<T: Serialize>(field: &str, value: Option<&T>) -> Result<Cell, ResultPayloadError> {
    let encoded = value
        .map(EncodedVariant::from_serialize)
        .transpose()
        .map_err(|violation| violation.into_error(field, 0))?;
    Ok(Cell::Variant(encoded))
}

/// The microsecond timestamp cell of `value`, stored in the UTC spelling
/// every built-in result table declares.
fn time(value: Option<DateTime<Utc>>) -> Cell {
    Cell::Micros(value.map(|at| at.timestamp_micros()))
}

#[cfg(test)]
mod tests {
    //! Outcome-to-row mapping of the result tables.

    use std::collections::BTreeMap;

    use arrow::array::{Array, AsArray};
    use arrow::record_batch::RecordBatch;
    use chrono::TimeZone;
    use serde_json::Value;
    use wyrd_spec::card::drift::DriftMethod;
    use wyrd_spec::card::verifier::Check;
    use wyrd_spec::ids::FeatureName;
    use wyrd_spec::verification::execution::{
        RequirementDetail, RequirementOutcome, RequirementResult,
    };
    use wyrd_spec::verification::{DriftReport, DriftVerdict, FeatureDriftReport};

    use super::*;

    /// Owned identities of one binding execution, borrowed as a [`ResultRun`].
    struct TestRun {
        /// The execution.
        execution_id: ExecutionId,
        /// The application Run judged.
        run_id: RunId,
        /// Subject Card.
        subject: CardUid,
        /// Binding owner Card.
        owner: CardUid,
        /// The Verifier the result is written under.
        verifier: CardUid,
        /// Binding identity.
        binding: BindingId,
        /// Frozen inline Trigger.
        trigger: FrozenTarget,
        /// Scheduled window.
        window: DriftWindow,
    }

    impl TestRun {
        /// A binding execution over one fixed day.
        fn new() -> Self {
            Self {
                execution_id: ExecutionId::new_v7(),
                run_id: RunId::new(),
                subject: uid(),
                owner: uid(),
                verifier: uid(),
                binding: BindingId::new_v7(),
                trigger: FrozenTarget::Digest("sha256:t".to_owned()),
                window: DriftWindow {
                    start: at(-86_400),
                    end: at(0),
                },
            }
        }

        /// A builder for this execution with fixed times.
        fn builder(&self) -> ResultPayloadBuilder<'_> {
            ResultPayloadBuilder::new(
                ResultRun {
                    execution_id: self.execution_id,
                    run_id: Some(&self.run_id),
                    verifier_version: "1.2.0",
                    card_uid: &self.subject,
                    subject: None,
                    owner_card_uid: Some(&self.owner),
                    group_id: None,
                    deployment_environment: None,
                    binding_id: Some(self.binding),
                    trigger: Some(&self.trigger),
                    window: Some(&self.window),
                },
                &self.verifier,
                at(10),
                at(20),
            )
        }
    }

    /// Fixed instant `seconds` after 2026-09-22T00:00:00Z.
    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 22, 0, 0, 0)
            .single()
            .expect("valid instant")
            + chrono::Duration::seconds(seconds)
    }

    /// Mint a Card UID.
    fn uid() -> CardUid {
        CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UUIDv7 is a valid Card UID")
    }

    /// A failed outcome with one two-feature drift requirement, one with a
    /// non-finite score, and one assertion requirement with no detail.
    fn outcome() -> ExecutedOutcome {
        let feature = |name: &str, score: f64, verdict| {
            let name = FeatureName::new(name).expect("valid feature name");
            (
                name.clone(),
                FeatureDriftReport {
                    feature: name,
                    score: Some(score),
                    threshold: Some(0.2),
                    verdict,
                    evidence: None,
                },
            )
        };
        let requirement = |id: &str, detail| ExecutedRequirement {
            result: RequirementResult {
                lineage: None,
                id: TaskId::new(id).expect("valid task id"),
                step: None,
                item_index: None,
                iteration_index: None,
                statement: id.to_owned(),
                outcome: RequirementOutcome::Failed,
                reason: "drifted".to_owned(),
                actual: None,
                citations: Vec::new(),
                rejected_citations: Vec::new(),
                data: None,
                detail,
            },
            check: serde_json::from_value::<Check>(serde_json::json!({
                "kind": "assert", "path": "inputs.x", "operator": "equals", "expected": true
            }))
            .expect("assert check decodes"),
            provenance: None,
            tool_calls: Vec::new(),
        };
        ExecutedOutcome {
            verdict: VerificationVerdict::Failed,
            requirements: vec![
                requirement(
                    "income_stable",
                    Some(RequirementDetail::Drift(DriftReport {
                        method: DriftMethod::Psi,
                        features: BTreeMap::from([
                            feature("dti", f64::NAN, DriftVerdict::Inconclusive),
                            feature("income", 0.4, DriftVerdict::Drift),
                        ]),
                        verdict: DriftVerdict::Drift,
                    })),
                ),
                requirement("asserted", None),
            ],
            steps: Vec::new(),
            evidence: BTreeMap::new(),
        }
    }

    /// The retained projection agrees with the direct redaction while avoiding
    /// copies of discarded captured values.
    #[test]
    fn registered_retained_projection_matches_redaction() {
        let mut native = outcome();
        let rule = serde_json::json!({"kind":"Requirement", "name":"rule", "version":"1.0.0", "uid":uid()});
        let verifier = serde_json::json!({"kind":"Verifier", "name":"verifier", "version":"1.0.0", "uid":uid()});
        native.requirements[0].result.lineage = Some(
            serde_json::from_value(serde_json::json!({
                "rule":rule, "set_refs":[], "direct":true, "verifier":verifier,
                "subject":null, "execution_id":ExecutionId::new_v7()
            }))
            .expect("lineage"),
        );
        let projection = crate::components::cards::requirements::retained_output(&native);
        crate::components::cards::requirements::redact_output(&mut native);
        assert_eq!(projection, native);
    }

    /// The one-row batch `row` builds into.
    ///
    /// # Panics
    ///
    /// Panics when the row does not build.
    fn project(row: &ResultRow) -> RecordBatch {
        StagedRow::project(std::slice::from_ref(&row.row)).expect("row projects")
    }

    /// Read one UTF-8 cell.
    fn cell(batch: &RecordBatch, column: &str, row: usize) -> Option<String> {
        let array = batch
            .column_by_name(column)
            .unwrap_or_else(|| panic!("{column} column exists"))
            .as_string::<i32>();
        array.is_valid(row).then(|| array.value(row).to_owned())
    }

    /// The output row precedes the summary and stores the requirements and
    /// steps with a non-finite score as null but no verdict, and the
    /// evidence the engine added only when it added some; the summary
    /// carries no payload. Both rows carry the payload's result identity
    /// and name the execution.
    ///
    /// # Panics
    /// Panics when the outcome maps to other rows, or the output loses or
    /// invents an added slot's original.
    #[test]
    fn outcome_writes_output_then_summary() {
        let run = TestRun::new();
        let outcome = outcome();
        let payload = run.builder().build(&outcome).expect("outcome maps");
        let [output, summary] = payload.rows() else {
            panic!("output then summary");
        };
        assert_eq!(output.table, "bifrost.verification.execution_outputs");
        assert_eq!(summary.table, "bifrost.verification.results");
        let execution = run.execution_id.to_string();
        let (output, summary) = (project(output), project(summary));
        for batch in [&output, &summary] {
            assert_eq!(batch.num_rows(), 1);
            assert_eq!(
                cell(batch, "result_id", 0),
                Some(payload.result_id().to_string())
            );
            assert_eq!(cell(batch, "execution_id", 0).as_ref(), Some(&execution));
        }
        let summary = &summary;
        assert_eq!(cell(summary, "verdict", 0).as_deref(), Some("failed"));
        assert_eq!(
            cell(summary, RUN_ID, 0).as_deref(),
            Some(run.run_id.as_str())
        );
        assert!(summary.column_by_name(OUTPUT).is_none());
        let stored = wyrd_queue::variant::variant_cell_to_json(
            output
                .column_by_name(OUTPUT)
                .expect("output column")
                .as_ref(),
            0,
        )
        .expect("output Variant decodes");
        let mut expected = serde_json::to_value(&outcome).expect("outcome encodes");
        expected["requirements"][0]["detail"]["drift"]["features"]["dti"]["score"] = Value::Null;
        let object = expected.as_object_mut().expect("outcome object");
        object.remove("evidence");
        object.remove("verdict");
        assert_eq!(stored, expected, "the output omits verdict and evidence");

        let mut consumed = outcome;
        let original: InputDeclaration = serde_json::from_value(serde_json::json!({
            "kind": "artifact",
            "artifact": {"kind": "Artifact", "name": "report", "version": "1.0.0", "uid": "0190b3a1-7c2e-7d4f-8a6b-1c2d3e4f5a6b"},
            "path": "metrics/eval.csv",
        }))
        .expect("an Artifact file declaration");
        consumed.evidence =
            BTreeMap::from([(SlotName::new("consumed_1").expect("slot"), original.clone())]);
        let payload = run.builder().build(&consumed).expect("outcome maps");
        let stored = wyrd_queue::variant::variant_cell_to_json(
            project(&payload.rows()[0])
                .column_by_name(OUTPUT)
                .expect("output column")
                .as_ref(),
            0,
        )
        .expect("output Variant decodes");
        assert_eq!(
            stored["evidence"],
            serde_json::json!({"consumed_1": original}),
            "the output keeps the original of each slot the engine added"
        );
    }

    /// Two attempts of one execution each mint their own result identity
    /// while naming the same execution, so a reclaimed attempt's result can
    /// never be read in place of the winning one.
    ///
    /// # Panics
    /// Panics when the two payloads share a result identity, name different
    /// executions, or build their rows under separate schemas, which would
    /// cost the Scribe outbox a deep schema comparison per row.
    #[test]
    fn each_built_payload_mints_its_own_result_identity() {
        let run = TestRun::new();
        let outcome = outcome();
        let first = run.builder().build(&outcome).expect("outcome maps");
        let second = run.builder().build(&outcome).expect("outcome maps");
        assert_ne!(first.result_id(), second.result_id());
        let execution = |payload: &ResultPayload| {
            let summary = payload.rows().last().expect("a summary row");
            cell(&project(summary), "execution_id", 0)
        };
        assert_eq!(execution(&first), Some(run.execution_id.to_string()));
        assert_eq!(execution(&first), execution(&second));
        for (ours, theirs) in first.rows().iter().zip(second.rows()) {
            assert!(Arc::ptr_eq(ours.row.schema(), theirs.row.schema()));
        }
    }

    /// Encoding a value's serialized text yields the same Variant bytes as
    /// encoding it through `serde_json::Value`, which the payload builder no
    /// longer does: object keys keep their serialization order, a
    /// non-finite score is null, and integers and doubles keep their exact
    /// text.
    ///
    /// # Panics
    /// Panics when the two encodings of the outcome or of the open JSON
    /// value differ.
    #[test]
    fn variants_encode_alike_from_text_and_from_values() {
        let open = serde_json::json!({
            "zeta": [1, -2, 18_446_744_073_709_551_615_u64, 0.1, 1e300, -0.0],
            "alpha": {"nested": {"z": null, "a": true}, "text": "\u{e9}\u{1f600}\"q\""},
            "mid": [[], {}, [{"b": 2, "a": 1}]],
        });
        let outcome = outcome();
        let via_value = |value: Value| EncodedVariant::from_json(&value).expect("value encodes");
        let via_text = |text: String| EncodedVariant::from_json_text(&text).expect("text encodes");
        assert_eq!(
            via_value(serde_json::to_value(&outcome).expect("outcome serializes")),
            via_text(serde_json::to_string(&outcome).expect("outcome serializes")),
        );
        assert_eq!(
            via_value(open.clone()),
            via_text(serde_json::to_string(&open).expect("value serializes")),
        );
    }

    /// One refusal case: the expected problem, the mutation applied to valid
    /// summary columns, and the column name the refusal reports.
    type ColumnCase = (&'static str, fn(&mut Vec<NamedColumn>), &'static str);

    /// Authored columns that omit, repeat, or invent a table field name are
    /// refused with the named problem before any batch is assembled.
    ///
    /// # Panics
    /// Panics when a mismatch is not refused as named.
    #[test]
    fn missing_duplicate_and_unexpected_columns_are_refused() {
        let run = TestRun::new();
        let builder = run.builder();
        let cases: [ColumnCase; 3] = [
            (
                "missing",
                |columns| columns.retain(|(name, _)| *name != "verdict"),
                "verdict",
            ),
            (
                "duplicate",
                |columns| columns.push(("verdict", Cell::text(Some("passed")))),
                "verdict",
            ),
            (
                "unexpected",
                |columns| columns.push(("bogus", Cell::text(Some("x")))),
                "bogus",
            ),
        ];
        for (expected_problem, mutate, expected_column) in cases {
            let mut columns = builder
                .summary(VerificationResultId::new_v7(), &outcome())
                .expect("summary authors");
            mutate(&mut columns);
            let error = builder
                .finish::<ResultsTable>(columns)
                .expect_err("mismatched columns are refused");
            assert!(
                matches!(
                    &error,
                    ResultPayloadError::ColumnMismatch { column, problem }
                        if column == expected_column && *problem == expected_problem
                ),
                "{expected_problem}: got {error:?}"
            );
        }
    }
}
