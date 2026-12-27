//! The `bifrost.verification.deliveries` row of one settled delivery attempt.

use std::sync::{Arc, LazyLock, Mutex};

use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use bifrost_oracle::tables::staged::{Cell, StagedRow};
use bifrost_oracle::tables::{DeliveriesTable, DomainTable};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use wyrd_server_outbox::{ScribeTable, ScribeWrite};
use wyrd_spec::auth::Attribution;
use wyrd_spec::card::operator::OperatorFailureContext;
use wyrd_spec::destination::{DeliveryFailureReason, DeliveryOutcome};
use wyrd_spec::error::WyrdError;
use wyrd_spec::ids::OperatorDispatchId;
use wyrd_spec::vala::managed_columns::{RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID};
use wyrd_sql::queries::operator_dispatches::FrozenDestination;

/// The one schema every staged outcome shares: the table's fields, then the
/// workload, subject, and run columns Scribe attributes rows by.
static SCHEMA: LazyLock<SchemaRef> = LazyLock::new(|| {
    let mut fields = DeliveriesTable::arrow_fields();
    fields.extend(
        [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID]
            .map(|name| Field::new(name, DataType::Utf8, true)),
    );
    Arc::new(Schema::new(fields))
});

/// One outcome of a dispatch, as it is recorded.
pub(super) struct DeliveryRecord<'a> {
    /// The principal the execution served, and the one that ran it.
    pub(super) attribution: Attribution,
    /// The frozen target; absent for an HTTP reaction.
    pub(super) destination: Option<&'a FrozenDestination>,
    /// The frozen failure context as stored.
    pub(super) failure_context: &'a Value,
    /// Attempts charged when the outcome settled.
    pub(super) attempt: i32,
    /// How the dispatch was left.
    pub(super) outcome: DeliveryOutcome,
    /// Stable reason of a retry or failure.
    pub(super) reason: Option<DeliveryFailureReason>,
    /// When a retry becomes eligible.
    pub(super) next_attempt_at: Option<DateTime<Utc>>,
    /// When the outcome was observed.
    pub(super) occurred_at: DateTime<Utc>,
}

impl DeliveryRecord<'_> {
    /// The fenced write of this outcome. Its batch derives from the dispatch,
    /// attempt, and outcome, so one outcome is recorded once.
    ///
    /// # Errors
    /// Returns an internal error when the frozen context is malformed or a
    /// value does not fit its column.
    pub(super) fn into_write(self) -> Result<ScribeWrite, WyrdError> {
        let failed = |error: &dyn std::fmt::Display| {
            WyrdError::internal(format!("delivery outcome row: {error}"))
        };
        let context: OperatorFailureContext =
            serde_json::from_value(self.failure_context.clone()).map_err(|error| failed(&error))?;
        let outcome = <&str>::from(self.outcome);
        let channel = self
            .destination
            .map(|frozen| serde_json::to_string(&frozen.channel))
            .transpose()
            .map_err(|error| failed(&error))?;
        let cells = SCHEMA
            .fields()
            .iter()
            .map(|field| match field.name().as_str() {
                "dispatch_id" => Cell::text(Some(context.dispatch_id.to_string())),
                "execution_id" => Cell::text(Some(context.execution_id.to_string())),
                "binding_id" => Cell::text(Some(context.binding_id.to_string())),
                "verifier_card_uid" => Cell::text(Some(context.verifier_card_uid.as_str())),
                "verifier_ref" => Cell::text(Some(context.verifier_ref.as_str())),
                "subject_ref" => Cell::text(Some(context.subject_ref.as_str())),
                "destination_id" => Cell::text(
                    self.destination
                        .map(|frozen| frozen.destination_id.to_string()),
                ),
                "destination_name" => {
                    Cell::text(self.destination.map(|frozen| frozen.name.as_str()))
                }
                "destination_revision" => Cell::Int(self.destination.map(|frozen| frozen.revision)),
                "message_source" => Cell::text(
                    self.destination
                        .map(|frozen| <&str>::from(frozen.message_source)),
                ),
                "channel" => Cell::text(channel.as_deref()),
                "attempt" => Cell::Int(Some(self.attempt.into())),
                "outcome" => Cell::text(Some(outcome)),
                "reason" => Cell::text(self.reason.map(<&str>::from)),
                "next_attempt_at" => {
                    Cell::Micros(self.next_attempt_at.map(|at| at.timestamp_micros()))
                }
                "occurred_at" => Cell::Micros(Some(self.occurred_at.timestamp_micros())),
                SUBJECT_CARD_UID => Cell::text(Some(context.subject_uid.as_str())),
                // Shared dimensions and the workload and run columns.
                _ => Cell::text(None::<&str>),
            })
            .collect();
        Ok(ScribeWrite::Fenced {
            table: ScribeTable::Deliveries,
            batch: batch(context.dispatch_id, self.attempt, outcome),
            row: StagedRow::new(Arc::clone(&SCHEMA), cells).map_err(|error| failed(&error))?,
            attribution: self.attribution,
            activity: None,
            acked: Mutex::new(None),
        })
    }
}

/// The batch identity of one outcome of one attempt, a UUIDv7-shaped digest.
fn batch(dispatch: OperatorDispatchId, attempt: i32, outcome: &str) -> Uuid {
    let digest = Sha256::new()
        .chain_update(b"wyrd.verification.delivery.v1")
        .chain_update(dispatch.as_uuid().as_bytes())
        .chain_update(attempt.to_be_bytes())
        .chain_update(outcome.as_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}
