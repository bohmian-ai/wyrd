//! `bifrost.system.destination_tests` — notification destination test sends,
//! one row per test whose send was attempted.
//!
//! Owns the table's authored schema and physical layout only; the delivery
//! owner stages each row on the Scribe outbox once the outcome is known.

use arrow::datatypes::Field;
use wyrd_spec::vala::api::PhysicalLayoutWire;

use crate::catalog::TableRef;
use crate::namespaces::BifrostNamespace;
use crate::tables::fields::{boolean, ts_us_utc, utf8};
use crate::tables::{DomainTable, PayloadClass, daily_layout, sort_desc, with_shared_dimensions};

/// `bifrost.system.destination_tests` — one row per notification test send.
///
/// Test sends are kept apart from delivery outcomes and permission audit: a
/// test belongs to no execution, binding, or dispatch. `destination_id` is
/// the saved destination the test names, null for a draft that edits none, and
/// `draft` says whether the target sent to was unsaved. `provider`,
/// `connection`, and `routing` are the non-secret target, `outcome` is
/// `accepted`, `failed`, or `unknown`, and `reason` the stable code of the
/// last two. No credential, message, or provider response is stored.
///
/// Rows describe destination configuration, which `destinations:read` guards,
/// so a tenant principal's SQL over the table is refused, as it is for
/// `bifrost.system.query_profiles`.
pub struct DestinationTestsTable;

impl DestinationTestsTable {
    /// Whether `table` is `bifrost.system.destination_tests`.
    #[must_use]
    pub fn is(table: &TableRef) -> bool {
        table.namespace == BifrostNamespace::Audit && table.name == Self::NAME
    }
}

impl DomainTable for DestinationTestsTable {
    /// Lives in `bifrost.system`, which no public writer may write.
    const NAMESPACE: &'static str = "system";
    /// Table segment of the fixed `bifrost.system.destination_tests` FQN.
    const NAME: &'static str = "destination_tests";
    /// Holds no message or provider content.
    const PAYLOAD_CLASS: PayloadClass = PayloadClass::Standard;

    /// Authored columns in order; managed correlation and system columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            utf8("test_id", false),
            utf8("destination_id", true),
            boolean("draft", false),
            utf8("provider", false),
            utf8("connection", false),
            utf8("routing", false),
            utf8("outcome", false),
            utf8("reason", true),
            ts_us_utc("tested_at", false),
        ])
    }

    /// Daily partitions on `tested_at`, newest first, Bloom-pruned on the test
    /// and the destination a history read looks up.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            "tested_at",
            vec![sort_desc("tested_at")],
            &["test_id", "destination_id"],
        )
    }
}
