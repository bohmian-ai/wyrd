//! `bifrost.verification.executions` — the narrow lifecycle of every
//! Verifier execution, one row per published lifecycle version.
//!
//! Owns the table's authored schema and physical layout only.

use arrow::datatypes::Field;

use crate::tables::fields::{int64, ts_us_utc, utf8};
use crate::tables::{DomainTable, daily_layout, sort_asc, with_shared_dimensions};
use wyrd_spec::vala::api::PhysicalLayoutWire;

/// `bifrost.verification.executions` — one row per published lifecycle
/// version of one execution.
///
/// The greatest `lifecycle_version` of an `execution_id` is its current
/// published state; a repeated version is the same row again. `origin` says
/// what admitted it and `status` what that version records, in effect since
/// `effective_at` and observed at `recorded_at`. `input_digest` is present
/// once its input was activated. The managed `subject_card_uid`,
/// `workload_card_uid` and `run_id` columns and the shared subject dimensions
/// name its trusted parent, owning Service and application Run.
///
/// Only a terminal version carries what ended the execution: the selected
/// `accepted_revision` and `accepted_digest` when it has any progress, and
/// `disposition` with a sanitized `error_code` and `error_message` when it
/// has no result. Only the winning result carries `result_id`, `verdict`,
/// `started_at` and `ended_at`. No column holds a payload or a step.
pub struct ExecutionsTable;

impl DomainTable for ExecutionsTable {
    /// Lives in `bifrost.verification`, the namespace the catalog registers it under.
    const NAMESPACE: &'static str = "verification";
    /// Table segment of the fixed `bifrost.verification.executions` FQN.
    const NAME: &'static str = "executions";

    /// Authored columns in order; managed correlation and system columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            utf8("execution_id", false),
            ts_us_utc("admission_at", false),
            int64("lifecycle_version", false),
            utf8("origin", false),
            utf8("status", false),
            ts_us_utc("effective_at", false),
            ts_us_utc("recorded_at", false),
            utf8("input_digest", true),
            utf8("verifier_card_uid", false),
            utf8("verifier_version", false),
            utf8("binding_id", true),
            utf8("group_id", true),
            utf8("trigger_identity", true),
            ts_us_utc("window_start", true),
            ts_us_utc("window_end", true),
            int64("accepted_revision", true),
            utf8("accepted_digest", true),
            utf8("disposition", true),
            utf8("error_code", true),
            utf8("error_message", true),
            utf8("result_id", true),
            utf8("verdict", true),
            ts_us_utc("started_at", true),
            ts_us_utc("ended_at", true),
        ])
    }

    /// Daily partitions on `admission_at`, clustered by admission and
    /// execution, Bloom-pruned on the identities discovery looks up.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            "admission_at",
            vec![sort_asc("admission_at"), sort_asc("execution_id")],
            &[
                "execution_id",
                "result_id",
                "verifier_card_uid",
                "binding_id",
                "group_id",
                "subject_card_uid",
                "run_id",
            ],
        )
    }
}
