//! How executions are admitted, and the reader of the records kept beside
//! their histories.
//!
//! An execution's admitted input is revision zero of its own history and is
//! read there. [`InputResolver`] reads the two records other callers accept
//! for it: published deferred evidence and approval decisions. One not visible
//! yet is absent, never fabricated.

use std::collections::BTreeMap;

use arrow::array::{Array, RecordBatch};
use arrow::util::display::array_value_to_string;
use chrono::{DateTime, Utc};
use serde_json::Value;
use wyrd_spec::auth::{CardPermissionScope, PrincipalId};
use wyrd_spec::card::verifier::SourceField;
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::{ApprovalId, CardName, CardUid, EvidenceId, ExecutionId, SlotName};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::verification::execution::{ApprovalReceipt, ApprovalStatus};

use super::drift::ObservationWindow;
pub use vala_verify_history::{GroupSelector, SelectionRange, SlotSelection, SourceRef};
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};
use wyrd_sql::queries::verifier_executions::ExecutionOrigin;

/// How an execution was created, recorded as its lifecycle's `origin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputOrigin {
    /// A synchronous direct verification, which has no queue row.
    Direct,
    /// A queued caller submission.
    Submitted,
    /// A `group_end` binding's judgment of one settled selection.
    Group,
    /// A scheduled drift occurrence.
    Schedule,
    /// A `pull_request` binding's admission of one pinned PR source.
    PullRequest,
}

impl From<ExecutionOrigin> for InputOrigin {
    /// The public origin of a queued execution.
    fn from(origin: ExecutionOrigin) -> Self {
        match origin {
            ExecutionOrigin::Manual => Self::Submitted,
            ExecutionOrigin::Group => Self::Group,
            ExecutionOrigin::Schedule => Self::Schedule,
            ExecutionOrigin::PullRequest => Self::PullRequest,
        }
    }
}

impl InputOrigin {
    /// The stored `origin` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Submitted => "submitted",
            Self::Group => "group",
            Self::Schedule => "schedule",
            Self::PullRequest => "pull_request",
        }
    }

    /// Decode a stored `origin`, `None` outside the closed set.
    #[must_use]
    pub fn parse(stored: &str) -> Option<Self> {
        [
            Self::Direct,
            Self::Submitted,
            Self::Group,
            Self::Schedule,
            Self::PullRequest,
        ]
        .into_iter()
        .find(|origin| origin.as_str() == stored)
    }
}

/// The one reader of deferred evidence and approval decisions, bound to the
/// query caller whose authority every statement runs under.
pub struct InputResolver<'q> {
    /// The authenticated caller or internal read principal.
    query: &'q AuthorizedQueryRunner,
    /// Deadline of one statement, in milliseconds; `None` for the default.
    deadline_ms: Option<i64>,
}

impl<'q> InputResolver<'q> {
    /// Read through `query`, bounding each statement by `deadline_ms`.
    #[must_use]
    pub const fn new(query: &'q AuthorizedQueryRunner, deadline_ms: Option<i64>) -> Self {
        Self { query, deadline_ms }
    }

    /// Every visible acceptance of deferred evidence for `input` of `source`,
    /// by subscribing Verifier version.
    ///
    /// # Errors
    /// Returns the query refusal or failure, and an internal error when a
    /// stored row is malformed.
    pub(crate) async fn published(
        &self,
        source: super::evidence::EvidenceSource<'_>,
        input: &SlotName,
    ) -> Result<BTreeMap<CardUid, super::evidence::Accepted>, WyrdError> {
        let batches = self
            .rows(&format!(
                "SELECT evidence_id, verifier_card_uid, sha256, value, recorded_at \
                 FROM bifrost.verification.evidence \
                 WHERE host = {} AND repository_id = {} AND \"commit\" = {} AND input = {}",
                quote(source.host),
                quote(source.repository_id.as_str()),
                quote(source.commit),
                quote(input.as_str()),
            ))
            .await?;
        let mut found = BTreeMap::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                let verifier = CardUid::new(text(batch, "verifier_card_uid", row)?)
                    .map_err(|error| invalid(error.to_string()))?;
                let evidence_id = EvidenceId::new(
                    uuid::Uuid::parse_str(&text(batch, "evidence_id", row)?)
                        .map_err(|error| invalid(error.to_string()))?,
                )
                .map_err(|error| invalid(error.to_string()))?;
                let recorded_at = timestamp(batch, "recorded_at", row)?;
                let accepted = super::evidence::Accepted {
                    published: super::evidence::Published {
                        evidence_id,
                        sha256: text(batch, "sha256", row)?,
                        value: decode(variant(batch, "value", row)?)?,
                    },
                    recorded_at,
                };
                found.insert(verifier, accepted);
            }
        }
        Ok(found)
    }

    /// Every visible decision of an approval occurrence of `execution_id`,
    /// by approval id.
    ///
    /// # Errors
    /// Returns the query refusal or failure, and an internal error when a
    /// stored row is malformed.
    pub(crate) async fn decisions(
        &self,
        execution_id: ExecutionId,
    ) -> Result<BTreeMap<ApprovalId, ApprovalReceipt>, WyrdError> {
        let batches = self
            .rows(&format!(
                "SELECT approval_id, decision, actor_id, reason, decided_at \
                 FROM bifrost.verification.approvals WHERE execution_id = {}",
                quote(&execution_id.to_string()),
            ))
            .await?;
        let mut found = BTreeMap::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                let parsed = |name: &str| {
                    text(batch, name, row).and_then(|value| {
                        uuid::Uuid::parse_str(&value).map_err(|error| invalid(error.to_string()))
                    })
                };
                let approval_id = ApprovalId::new(parsed("approval_id")?)
                    .map_err(|error| invalid(error.to_string()))?;
                let status = match text(batch, "decision", row)?.as_str() {
                    "approved" => ApprovalStatus::Approved,
                    "rejected" => ApprovalStatus::Rejected,
                    other => return Err(invalid(format!("unknown approval decision {other}"))),
                };
                let reason = (!column(batch, "reason")?.is_null(row))
                    .then(|| text(batch, "reason", row))
                    .transpose()?;
                found.insert(
                    approval_id,
                    ApprovalReceipt {
                        approval_id,
                        status,
                        actor_id: Some(PrincipalId::new(parsed("actor_id")?)),
                        decided_at: Some(timestamp(batch, "decided_at", row)?),
                        reason,
                    },
                );
            }
        }
        Ok(found)
    }

    /// Run `sql`, collecting its batches; a table the tenant never created
    /// reads as no rows.
    ///
    /// # Errors
    /// Returns the query refusal or failure.
    async fn rows(&self, sql: &str) -> Result<Vec<RecordBatch>, WyrdError> {
        let mut batches = Vec::new();
        let read = self.query.run_with(
            BifrostQueryRequest {
                params: Vec::new(),
                sql: sql.to_owned(),
                deadline_ms: self.deadline_ms,
                profile: false,
                row_limit: None,
            },
            |batch| {
                batches.push(batch);
                Ok(())
            },
        );
        match read.await {
            Err(error) if error.code() == TABLE_NOT_FOUND => Ok(Vec::new()),
            Err(error) => Err(error),
            Ok(_) => Ok(batches),
        }
    }
}

/// The resolved source values of one selection, by execution.
#[derive(Default)]
pub(super) struct Payloads {
    /// Each execution's input declarations, as JSON.
    pub(super) inputs: BTreeMap<ExecutionId, Value>,
    /// Each execution's selected output, as JSON.
    pub(super) outcomes: BTreeMap<ExecutionId, Value>,
}

impl Payloads {
    /// The value `execution` contributes for `field`, null when absent.
    ///
    /// A JSON input unwraps to its value and a trace input to its trace ID;
    /// a file or Artifact input is its declaration. An outcome is the named
    /// requirement's outcome in the selected result's output.
    pub(super) fn value(&self, execution: ExecutionId, field: &SourceField) -> Value {
        let found = match field {
            SourceField::Input(slot) => self
                .inputs
                .get(&execution)
                .and_then(|inputs| inputs.get(slot.as_str()))
                .and_then(
                    |declaration| match declaration.get("kind").and_then(Value::as_str) {
                        Some("json") => declaration.get("value"),
                        Some("trace") => declaration.get("trace_id"),
                        _ => Some(declaration),
                    },
                ),
            SourceField::Outcome(requirement) => self
                .outcomes
                .get(&execution)
                .and_then(|outcome| outcome.get("requirements"))
                .and_then(Value::as_array)
                .and_then(|requirements| {
                    requirements.iter().find(|item| {
                        item.get("id").and_then(Value::as_str) == Some(requirement.as_str())
                    })
                })
                .and_then(|item| item.get("outcome")),
        };
        found.cloned().unwrap_or(Value::Null)
    }
}

/// `value` as an escaped SQL string literal.
fn quote(value: &str) -> String {
    ObservationWindow::text(value)
}

/// The read parent row `row` of `batch` retains: its subject's exact scope;
/// `None` when the row does not name all of it.
///
/// # Errors
/// Returns an internal error when a column is absent or an identity is
/// malformed.
pub(crate) fn parent(
    batch: &RecordBatch,
    row: usize,
) -> Result<Option<CardPermissionScope>, WyrdError> {
    let (Some(kind), Some(name), Some(uid)) = (
        optional(batch, "subject_kind", row)?,
        optional(batch, "subject_name", row)?,
        optional(batch, "subject_card_uid", row)?,
    ) else {
        return Ok(None);
    };
    Ok(Some(CardPermissionScope::version(
        decode(Value::String(kind))?,
        CardName::new(name).map_err(|error| invalid(error.to_string()))?,
        CardUid::new(uid).map_err(|error| invalid(error.to_string()))?,
    )))
}

/// Text cell `row` of column `name`, unless null.
///
/// # Errors
/// Returns an internal error when the column is absent or the cell cannot be
/// displayed.
pub(crate) fn optional(
    batch: &RecordBatch,
    name: &str,
    row: usize,
) -> Result<Option<String>, WyrdError> {
    (!column(batch, name)?.is_null(row))
        .then(|| text(batch, name, row))
        .transpose()
}

/// Decode a stored JSON value as `T`.
///
/// # Errors
/// Returns an internal error naming the decode failure.
fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, WyrdError> {
    serde_json::from_value(value).map_err(|error| invalid(error.to_string()))
}

/// A malformed stored record as an internal error.
fn invalid(error: String) -> WyrdError {
    WyrdError::internal(format!("stored verification record is invalid: {error}"))
}

/// The `name` column of `batch`.
///
/// # Errors
/// Returns an internal error when the column is absent.
fn column<'a>(batch: &'a RecordBatch, name: &str) -> Result<&'a dyn Array, WyrdError> {
    batch
        .column_by_name(name)
        .map(AsRef::as_ref)
        .ok_or_else(|| invalid(format!("no {name} column")))
}

/// Non-null text cell `row` of column `name`.
///
/// # Errors
/// Returns an internal error when the column is absent or the cell is null
/// or cannot be displayed.
fn text(batch: &RecordBatch, name: &str, row: usize) -> Result<String, WyrdError> {
    let column = column(batch, name)?;
    if column.is_null(row) {
        return Err(invalid(format!("null {name}")));
    }
    array_value_to_string(column, row).map_err(|error| invalid(error.to_string()))
}

/// Timestamp cell `row` of microsecond column `name`.
///
/// # Errors
/// Returns an internal error when the column is absent, not a microsecond
/// timestamp, or the cell is null or out of range.
fn timestamp(batch: &RecordBatch, name: &str, row: usize) -> Result<DateTime<Utc>, WyrdError> {
    column(batch, name)?
        .as_any()
        .downcast_ref::<arrow::array::TimestampMicrosecondArray>()
        .filter(|times| !times.is_null(row))
        .and_then(|times| DateTime::from_timestamp_micros(times.value(row)))
        .ok_or_else(|| invalid(format!("{name} is not a timestamp")))
}

/// Variant cell `row` of column `name` as JSON.
///
/// # Errors
/// Returns an internal error when the column is absent or the cell does not
/// decode.
fn variant(batch: &RecordBatch, name: &str, row: usize) -> Result<Value, WyrdError> {
    wyrd_queue::variant::variant_cell_to_json(column(batch, name)?, row)
        .map_err(|error| invalid(format!("{name}: {error:?}")))
}

#[cfg(test)]
mod tests {
    //! Pure value mapping of resolved sources.

    use serde_json::json;
    use wyrd_spec::verification::TaskId;

    use super::*;

    /// Values unwrap JSON and trace inputs, keep other declarations, read
    /// requirement outcomes, and are null when absent.
    ///
    /// # Panics
    /// Panics when a value maps otherwise.
    #[test]
    fn values_unwrap_inputs_and_outcomes() {
        let (seen, missing) = (ExecutionId::new_v7(), ExecutionId::new_v7());
        let file = json!({"kind": "file", "sha256": "ab", "size_bytes": 1, "format": "png"});
        let payloads = Payloads {
            inputs: BTreeMap::from([(
                seen,
                json!({
                    "turn": {"kind": "json", "value": {"q": 1}},
                    "trace": {"kind": "trace", "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736"},
                    "frame": file,
                }),
            )]),
            outcomes: BTreeMap::from([(
                seen,
                json!({"requirements": [{"id": "on-topic", "outcome": "failed"}]}),
            )]),
        };
        let input = |slot| SourceField::Input(SlotName::new(slot).expect("invariant: valid slot"));
        let outcome =
            |id| SourceField::Outcome(TaskId::new(id).expect("invariant: valid requirement"));
        assert_eq!(payloads.value(seen, &input("turn")), json!({"q": 1}));
        assert_eq!(
            payloads.value(seen, &input("trace")),
            json!("4bf92f3577b34da6a3ce929d0e0e4736")
        );
        assert_eq!(payloads.value(seen, &input("frame")), file);
        assert_eq!(payloads.value(seen, &input("absent")), Value::Null);
        assert_eq!(payloads.value(missing, &input("turn")), Value::Null);
        assert_eq!(payloads.value(seen, &outcome("on-topic")), json!("failed"));
        assert_eq!(payloads.value(missing, &outcome("on-topic")), Value::Null);
    }

    /// Origins round-trip through their stored spelling.
    ///
    /// # Panics
    /// Panics when an origin spells or parses otherwise.
    #[test]
    fn origins_use_their_stored_spelling() {
        for (origin, stored) in [
            (InputOrigin::Direct, "direct"),
            (InputOrigin::Submitted, "submitted"),
            (InputOrigin::Group, "group"),
            (InputOrigin::Schedule, "schedule"),
            (InputOrigin::PullRequest, "pull_request"),
        ] {
            assert_eq!(origin.as_str(), stored);
            assert_eq!(InputOrigin::parse(stored), Some(origin));
        }
    }
}
