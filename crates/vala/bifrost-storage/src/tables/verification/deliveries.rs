//! `bifrost.verification.deliveries` — reaction delivery outcomes, one row per
//! settled attempt of a dispatch.
//!
//! Owns the table's authored schema and physical layout only; the delivery
//! worker stages each row on the Scribe outbox after the attempt's settlement
//! commits.

use arrow::datatypes::Field;
use wyrd_spec::vala::api::PhysicalLayoutWire;

use crate::catalog::TableRef;
use crate::namespaces::BifrostNamespace;
use crate::tables::fields::{int64, ts_us_utc, utf8};
use crate::tables::{
    DomainTable, PayloadClass, attributed_layout, daily_layout, with_shared_dimensions,
};

/// `bifrost.verification.deliveries` — one row per settled delivery attempt.
///
/// `dispatch_id` is one reaction of the failed `execution_id`; its attempts
/// share it. The `destination_*` columns, `message_source`, and `channel` are
/// what the dispatch froze when it was created, all null for an HTTP
/// reaction: `channel` is the non-secret connection, routing, and message
/// template as JSON, and `message_source` says whether the template was the
/// destination's default or the binding's own. `outcome` is `delivered`,
/// `retrying`, or `failed`, `reason` the stable code of the last two, and
/// `next_attempt_at` when a `retrying` dispatch becomes eligible again. No
/// credential, rendered message, or provider response is stored.
///
/// Rows are gated by `executions:read` on their subject like every
/// `bifrost.verification` table. They also describe destination
/// configuration, which `destinations:read` guards, so a tenant principal's
/// SQL over the table is refused, as it is for
/// `bifrost.system.destination_tests`.
pub struct DeliveriesTable;

impl DeliveriesTable {
    /// Whether `table` is `bifrost.verification.deliveries`.
    #[must_use]
    pub fn is(table: &TableRef) -> bool {
        table.namespace == BifrostNamespace::Verification && table.name == Self::NAME
    }
}

impl DomainTable for DeliveriesTable {
    /// Lives in `bifrost.verification`, whose rows follow their subject's read access.
    const NAMESPACE: &'static str = "verification";
    /// Table segment of the fixed `bifrost.verification.deliveries` FQN.
    const NAME: &'static str = "deliveries";
    /// Holds no rendered message or provider content.
    const PAYLOAD_CLASS: PayloadClass = PayloadClass::Standard;

    /// Authored columns in order; managed correlation and system columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            utf8("dispatch_id", false),
            utf8("execution_id", false),
            utf8("binding_id", false),
            utf8("verifier_card_uid", false),
            utf8("verifier_ref", false),
            utf8("subject_ref", false),
            utf8("destination_id", true),
            utf8("destination_name", true),
            int64("destination_revision", true),
            utf8("message_source", true),
            utf8("channel", true),
            int64("attempt", false),
            utf8("outcome", false),
            utf8("reason", true),
            ts_us_utc("next_attempt_at", true),
            ts_us_utc("occurred_at", false),
        ])
    }

    /// Daily partitions on `occurred_at`, attribution-sorted, Bloom-pruned on
    /// the shared attribution set and the identities a history read looks up.
    fn physical_layout() -> PhysicalLayoutWire {
        attributed_layout(
            daily_layout,
            "occurred_at",
            &["dispatch_id", "execution_id", "destination_id"],
        )
    }
}
