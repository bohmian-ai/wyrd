//! The `bifrost.verification.executions` row of one published lifecycle
//! version: pure mapping, no transport.
//!
//! [`ResultRun`] maps a [`Lifecycle`] onto the table's authored schema, taken
//! from the table's own declaration so the row can never drift from the
//! registered contract. The row carries no payload: inputs, state and
//! judgment detail live only in the history it selects. It also carries the
//! three correlation columns Scribe admits from a row-attributed payload:
//! `workload_card_uid` (the binding owner), `subject_card_uid` (the Card
//! verified; the Verifier is the authored `verifier_card_uid`), and `run_id`
//! (the application Run judged, null when none, as for scheduled drift).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::error::ArrowError;

use bifrost_oracle::tables::DomainTable as _;
use bifrost_oracle::tables::staged::{Cell, StagedRow};
use bifrost_oracle::tables::verification::ExecutionsTable;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Error as JsonError;
use vala_verify_history::{Disposition, Lifecycle};
use wyrd_spec::auth::CardPermissionScope;
use wyrd_spec::ids::{BindingId, CardUid, GroupId};
use wyrd_spec::vala::ids::RunId;
use wyrd_spec::vala::managed_columns::{
    DEPLOYMENT_ENVIRONMENT, RUN_ID, SERVICE_NAME, SERVICE_VERSION, SUBJECT_CARD_UID, SUBJECT_KIND,
    SUBJECT_NAME, SUBJECT_VERSION, WORKLOAD_CARD_UID,
};
use wyrd_spec::verification::{DriftWindow, FrozenTarget};

use super::inputs::InputOrigin;

/// Why a lifecycle version could not be mapped to its row.
///
/// Every variant is a defect of the values, not of the transport.
#[derive(Debug, thiserror::Error)]
pub enum ResultPayloadError {
    /// A value could not be encoded as canonical JSON.
    #[error("result JSON encoding failed")]
    Json(#[from] JsonError),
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

/// The one schema every row shares: the table's fields followed by the
/// [`CORRELATION`] columns.
///
/// Each row is staged on its own until the Scribe outbox builds a slice of
/// them into one batch, so one shared schema lets the outbox group rows by
/// pointer and spares every row its own field allocations.
static SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = ExecutionsTable::arrow_fields();
    fields.extend(CORRELATION.map(|name| Field::new(name, DataType::Utf8, true)));
    Arc::new(Schema::new(fields))
});

/// The correlation columns every row carries after its table's
/// fields, in this order.
const CORRELATION: [&str; 3] = [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID];

/// The identities of the execution a published version belongs to.
///
/// A borrowed view of the fields its row records, so queued and direct
/// executions share one mapping.
#[derive(Debug, Clone, Copy)]
pub struct ResultRun<'a> {
    /// The application Run judged, stored as the managed `run_id`; `None`
    /// when there is none, as for scheduled drift.
    pub run_id: Option<&'a RunId>,
    /// The Verifier Card, recorded as `verifier_card_uid`.
    pub verifier_uid: &'a CardUid,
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

impl ResultRun<'_> {
    /// Map one published `lifecycle` version to its
    /// `bifrost.verification.executions` row, admitted by `origin` at
    /// `admission_at` and in effect since `effective_at`.
    ///
    /// Only a terminal version fills the selected pair and its disposition,
    /// only one that stopped fills the error, and only a winner fills the
    /// result, verdict and interval.
    ///
    /// # Errors
    /// Returns a JSON error when the Trigger cannot be encoded, and the
    /// [`Self::assemble`] errors.
    pub fn lifecycle(
        &self,
        lifecycle: &Lifecycle,
        origin: InputOrigin,
        admission_at: DateTime<Utc>,
        effective_at: DateTime<Utc>,
    ) -> Result<StagedRow, ResultPayloadError> {
        self.assemble(self.columns(lifecycle, origin, admission_at, effective_at)?)
    }

    /// The named authored values of [`Self::lifecycle`]'s row.
    ///
    /// # Errors
    /// Returns a JSON error when the Trigger cannot be encoded.
    fn columns(
        &self,
        lifecycle: &Lifecycle,
        origin: InputOrigin,
        admission_at: DateTime<Utc>,
        effective_at: DateTime<Utc>,
    ) -> Result<Vec<NamedColumn>, JsonError> {
        let status: &'static str = lifecycle.status.into();
        let terminal = lifecycle.terminal.as_ref();
        let selected = terminal.and_then(|terminal| terminal.selected);
        let (won, error) = match terminal.map(|terminal| &terminal.disposition) {
            Some(Disposition::Won(won)) => (Some(won), None),
            Some(Disposition::Stopped(error)) => (None, Some(error)),
            None => (None, None),
        };
        let verdict = won.map(|won| <&'static str>::from(won.verdict));
        let window = self.window;
        Ok(vec![
            (
                "execution_id",
                Cell::text(Some(lifecycle.execution.to_string())),
            ),
            ("admission_at", time(Some(admission_at))),
            ("lifecycle_version", Cell::Int(Some(lifecycle.version))),
            ("origin", Cell::text(Some(origin.as_str()))),
            ("status", Cell::text(Some(status))),
            ("effective_at", time(Some(effective_at))),
            ("recorded_at", time(Some(effective_at))),
            (
                "input_digest",
                Cell::text(lifecycle.input.map(|input| input.to_string())),
            ),
            (
                "verifier_card_uid",
                Cell::text(Some(self.verifier_uid.as_str())),
            ),
            ("verifier_version", Cell::text(Some(self.verifier_version))),
            ("binding_id", Cell::text(self.binding())),
            ("group_id", Cell::text(self.group())),
            (
                "trigger_identity",
                Cell::text(self.trigger.map(canonical_json).transpose()?),
            ),
            ("window_start", time(window.map(|window| window.start))),
            ("window_end", time(window.map(|window| window.end))),
            (
                "accepted_revision",
                Cell::Int(selected.map(|selected| selected.revision)),
            ),
            (
                "accepted_digest",
                Cell::text(selected.map(|selected| selected.digest.to_string())),
            ),
            ("disposition", Cell::text(terminal.map(|_| status))),
            (
                "error_code",
                Cell::text(error.map(|error| error.code.as_str())),
            ),
            (
                "error_message",
                Cell::text(error.map(|error| error.message.as_str())),
            ),
            (
                "result_id",
                Cell::text(won.map(|won| won.result_id.to_string())),
            ),
            ("verdict", Cell::text(verdict)),
            ("started_at", time(won.map(|won| won.started_at))),
            ("ended_at", time(won.map(|won| won.ended_at))),
        ])
    }

    /// Order named values by [`SCHEMA`]'s table fields, then append the
    /// correlation values.
    ///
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
    fn assemble(&self, columns: Vec<NamedColumn>) -> Result<StagedRow, ResultPayloadError> {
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
            .subject
            .and_then(|subject| serde_json::to_value(subject.kind()).ok())
            .and_then(|kind| kind.as_str().map(str::to_owned));
        named.extend(
            [
                (SERVICE_NAME, None),
                (SERVICE_VERSION, None),
                (DEPLOYMENT_ENVIRONMENT, self.deployment_environment),
                (SUBJECT_KIND, subject_kind.as_deref()),
                (
                    SUBJECT_NAME,
                    self.subject.map(|subject| subject.name().as_str()),
                ),
                (SUBJECT_VERSION, None),
            ]
            .map(|(name, value)| (name, Cell::text(value))),
        );
        let fields = SCHEMA.fields();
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
            Cell::text(Some(self.card_uid.as_str())),
            Cell::text(self.run_id.map(RunId::as_str)),
        ]);
        Ok(StagedRow::new(Arc::clone(&SCHEMA), cells)?)
    }

    /// The binding owner Card UID, null for an execution with no binding.
    fn owner(&self) -> Option<String> {
        self.owner_card_uid.map(ToString::to_string)
    }

    /// The binding identity, null for an execution with no binding.
    fn binding(&self) -> Option<String> {
        self.binding_id.map(|binding| binding.to_string())
    }

    /// The caller group, null for an ungrouped execution.
    fn group(&self) -> Option<&str> {
        self.group_id.map(GroupId::as_str)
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

/// The microsecond timestamp cell of `value`, stored in the UTC spelling
/// every built-in result table declares.
fn time(value: Option<DateTime<Utc>>) -> Cell {
    Cell::Micros(value.map(|at| at.timestamp_micros()))
}

#[cfg(test)]
mod tests {
    //! Column binding of the published lifecycle row.

    use wyrd_spec::ids::ExecutionId;
    use wyrd_spec::verification::VerificationExecutionStatus;

    use super::*;

    /// One refusal case: the expected problem, the mutation applied to valid
    /// columns, and the column name the refusal reports.
    type ColumnCase = (&'static str, fn(&mut Vec<NamedColumn>), &'static str);

    /// Authored columns that omit, repeat, or invent a table field name are
    /// refused with the named problem before any batch is assembled.
    ///
    /// # Panics
    /// Panics when valid columns are refused or a mismatch is not refused as
    /// named.
    #[test]
    fn missing_duplicate_and_unexpected_columns_are_refused() {
        let uid = CardUid::from_uuid(uuid::Uuid::now_v7()).expect("UUIDv7 is a valid Card UID");
        let run = ResultRun {
            run_id: None,
            verifier_uid: &uid,
            verifier_version: "1.2.0",
            card_uid: &uid,
            subject: None,
            owner_card_uid: None,
            group_id: None,
            deployment_environment: None,
            binding_id: None,
            trigger: None,
            window: None,
        };
        let pending = Lifecycle {
            execution: ExecutionId::new_v7(),
            version: 1,
            status: VerificationExecutionStatus::Pending,
            input: None,
            terminal: None,
        };
        let now = Utc::now();
        let columns = || {
            run.columns(&pending, InputOrigin::SUBMITTED, now, now)
                .expect("columns are authored")
        };
        run.assemble(columns()).expect("every field is named once");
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
            let mut columns = columns();
            mutate(&mut columns);
            let error = run
                .assemble(columns)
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
