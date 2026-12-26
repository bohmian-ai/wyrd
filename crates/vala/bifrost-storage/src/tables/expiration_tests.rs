use super::*;

/// Static ledger of `(namespace, name, time_column, partition_transform, bloom_columns)`
/// for every built-in Bifrost table.
const BUILTIN_LAYOUT_LEDGER: &[(&str, &str, &str, PartitionTransformWire, &[&str])] = &[
    (
        "traces",
        "spans",
        "start_time_unix_nano",
        PartitionTransformWire::Hour,
        &["trace_id"],
    ),
    (
        "logs",
        "records",
        "time_unix_nano",
        PartitionTransformWire::Hour,
        &["trace_id"],
    ),
    (
        "metrics",
        "points",
        "time_unix_nano",
        PartitionTransformWire::Hour,
        &["metric_name", "series_id"],
    ),
    (
        "metrics",
        "series",
        "hour_unix_nano",
        PartitionTransformWire::Hour,
        &["series_id", "metric_name"],
    ),
    (
        "gateway",
        "calls",
        "started_at",
        PartitionTransformWire::Hour,
        &["call_id", "requested_deployment"],
    ),
    (
        "drift",
        "observations",
        "created_at",
        PartitionTransformWire::Day,
        &["series"],
    ),
    (
        "verification",
        "results",
        "ended_at",
        PartitionTransformWire::Day,
        &[
            "result_id",
            "execution_id",
            "verifier_card_uid",
            "binding_id",
            "group_id",
        ],
    ),
    (
        "verification",
        "execution_inputs",
        "recorded_at",
        PartitionTransformWire::Day,
        &[
            "execution_id",
            "verifier_card_uid",
            "binding_id",
            "group_id",
        ],
    ),
    (
        "verification",
        "execution_outputs",
        "ended_at",
        PartitionTransformWire::Day,
        &["result_id", "execution_id"],
    ),
    (
        "verification",
        "execution_events",
        "occurred_at",
        PartitionTransformWire::Day,
        &["event_id", "execution_id", "verifier_card_uid"],
    ),
    (
        "verification",
        "evidence",
        "recorded_at",
        PartitionTransformWire::Day,
        &["evidence_id", "commit", "verifier_card_uid"],
    ),
    (
        "verification",
        "approvals",
        "decided_at",
        PartitionTransformWire::Day,
        &["approval_id", "execution_id"],
    ),
    (
        "verification",
        "deliveries",
        "occurred_at",
        PartitionTransformWire::Day,
        &["dispatch_id", "execution_id", "destination_id"],
    ),
    (
        "storage",
        "objects",
        "recorded_at",
        PartitionTransformWire::Day,
        &["storage_path", "sha256"],
    ),
    (
        "experiments",
        "runs",
        "started_at",
        PartitionTransformWire::Day,
        &[],
    ),
    (
        "experiments",
        "parameters",
        "run_started_at",
        PartitionTransformWire::Day,
        &[],
    ),
    (
        "experiments",
        "artifacts",
        "run_started_at",
        PartitionTransformWire::Day,
        &[],
    ),
    (
        "experiments",
        "run_cards",
        "run_started_at",
        PartitionTransformWire::Day,
        &[],
    ),
    (
        "experiments",
        "metrics",
        "observed_at",
        PartitionTransformWire::Day,
        &[],
    ),
    (
        "experiments",
        "hardware",
        "observed_at",
        PartitionTransformWire::Day,
        &[],
    ),
    (
        "rum",
        "events",
        "wyrd_ingested_at",
        PartitionTransformWire::Hour,
        &["application_id", "session_id", "event_id", "trace_id"],
    ),
    (
        "system",
        "audit_log",
        "created_at",
        PartitionTransformWire::Day,
        &[],
    ),
    (
        "system",
        "query_profiles",
        "recorded_at",
        PartitionTransformWire::Day,
        &["wyrd_request_id"],
    ),
    (
        "system",
        "destination_tests",
        "tested_at",
        PartitionTransformWire::Day,
        &["test_id", "destination_id"],
    ),
    (
        "system",
        "usage_hourly",
        "accepted_at",
        PartitionTransformWire::Day,
        &["delivery_id"],
    ),
    (
        "system",
        "storage_hourly",
        "hour_start",
        PartitionTransformWire::Day,
        &["origin"],
    ),
    (
        "github",
        "pull_request_reviews",
        "observed_at",
        PartitionTransformWire::Day,
        &[
            "host",
            "repository_id",
            "pr_number",
            "head_sha",
            "generation",
            "request_key",
            "delivery_id",
            "execution_id",
            "verifier_card_uid",
        ],
    ),
];

/// Returns the storage ledger's pinned `(time_column, partition_transform,
/// bloom_columns)` for the built-in `namespace`.`name`.
///
/// # Panics
///
/// Panics when the built-in has no ledger row; `fqn` names it.
pub(super) fn builtin_layout_ledger(
    namespace: &str,
    name: &str,
    fqn: &str,
) -> (
    &'static str,
    PartitionTransformWire,
    &'static [&'static str],
) {
    BUILTIN_LAYOUT_LEDGER
        .iter()
        .find(|(ns, tbl, ..)| *ns == namespace && *tbl == name)
        .map_or_else(
            || panic!("{fqn} declares no pinned time column"),
            |(_, _, time_col, transform, blooms)| (*time_col, *transform, *blooms),
        )
}

/// Usage history keeps 13 calendar months by default and at least, every
/// other built-in is retained, every dataset is tenant-owned with no bound
/// or default, and an unknown name is retained.
///
/// # Panics
///
/// Panics when a resolved declaration differs from its table's.
#[test]
fn table_expiration_resolves_declarations() {
    use crate::namespaces::BifrostNamespace;
    for definition in &BUILTIN_TABLES {
        let namespace = BifrostNamespace::from_domain_namespace(definition.namespace)
            .expect("built-in namespace resolves");
        assert_eq!(
            table_expiration(namespace, definition.name),
            definition.expiration
        );
    }
    let thirteen_months = Some(wyrd_spec::vala::expiration::ExpirationHorizon::months(13));
    assert_eq!(
        table_expiration(BifrostNamespace::Audit, UsageHourlyTable::NAME),
        ExpirationDeclaration::Tenant {
            minimum: thirteen_months,
            default: thirteen_months,
        }
    );
    assert_eq!(
        table_expiration(BifrostNamespace::Datasets, "events"),
        ExpirationDeclaration::TENANT
    );
    assert_eq!(
        table_expiration(BifrostNamespace::Rum, RumEventsTable::NAME),
        ExpirationDeclaration::TENANT,
        "browser events retain until a tenant administrator sets a horizon"
    );
    assert_eq!(
        table_expiration(BifrostNamespace::Traces, "not_a_table"),
        ExpirationDeclaration::Retained
    );
    assert_eq!(
        expirable_builtins().count(),
        BUILTIN_TABLES
            .iter()
            .filter(|definition| definition.expiration != ExpirationDeclaration::Retained)
            .count()
    );
}
