use arrow::array::{
    ArrayRef, BinaryArray, BooleanArray, Int64Array, StringArray, StructArray, make_array,
    new_null_array,
};
use arrow::buffer::NullBuffer;
use arrow::datatypes::{DataType, TimeUnit as ArrowTimeUnit};
use arrow::record_batch::RecordBatch;
use std::collections::HashMap;
use std::sync::Arc;
use wyrd_tonic::otlp::common::v1::any_value::Value;
use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue};

use super::*;
use fields::{boolean, float64, int64, ts_us_utc, utf8};
use wyrd_queue::variant::VariantViolation;
use wyrd_spec::vala::api::{VARIANT_MAX_DEPTH, VARIANT_MAX_ENCODED_BYTES};
use wyrd_spec::vala::{ACT_PRINCIPAL_ID, SUB_PRINCIPAL_ID};
use wyrd_types::variant::variant_field;

/// The registry owns three `OTel` signal tables and no removed physical name.
///
/// The trace-child and `GenAI` tables were registered physical schemas
/// that no writer ever filled; a canonical span now carries its own
/// events, links, and `GenAI` promotions. Absence is enforced here by the
/// closed registry itself: a removed name cannot resolve, so nothing
/// downstream can create, query, or maintain it.
///
/// # Panics
///
/// Panics when a canonical signal table stops resolving or a removed
/// physical name resolves again.
#[test]
fn canonical_otel_registry_has_no_child_or_genai_tables() {
    for (namespace, name) in [
        ("traces", "spans"),
        ("logs", "records"),
        ("metrics", "points"),
    ] {
        assert!(
            builtin_table(namespace, name).is_some(),
            "the canonical {namespace}.{name} signal table resolves"
        );
    }
    for (namespace, name) in [
        ("traces", "events"),
        ("traces", "links"),
        ("genai", "messages"),
        ("genai", "embeddings"),
        ("genai", "tool_calls"),
        ("genai", "memory"),
        ("eval", "runs"),
        ("eval", "assertions"),
        ("eval", "result_items"),
        ("eval", "observations"),
    ] {
        assert!(
            builtin_table(namespace, name).is_none(),
            "the removed bifrost.{namespace}.{name} table must not resolve"
        );
    }
    let fqns = builtin_fqns();
    assert_eq!(BUILTIN_TABLES.len(), fqns.len());
    assert!(
        !fqns.iter().any(|fqn| fqn.starts_with("bifrost.genai.")),
        "no GenAI namespace table remains: {fqns:?}"
    );
}

#[test]
fn registry_definition_and_trait_schema_match() {
    let spans = builtin_table("traces", "spans").expect("spans definition");
    assert_eq!(
        (spans.schema_fingerprint)(),
        SpansTable::schema_fingerprint()
    );
    assert_eq!((spans.schema)(), SpansTable::schema());
}

/// The wire zone clients and the server spell stored timestamps with is
/// the one iceberg-rust reads a `timestamptz` back with.
///
/// # Panics
///
/// Panics when the two spellings differ.
#[test]
fn the_wire_utc_zone_is_icebergs() {
    assert_eq!(
        wyrd_spec::vala::api::UTC_TIME_ZONE,
        iceberg::arrow::UTC_TIME_ZONE
    );
}

/// Every built-in keeps its managed columns and a stable fingerprint, and
/// carries no tenant row column.
///
/// # Panics
///
/// Panics when a built-in's fingerprint is unset or unstable, or its
/// physical schema lacks `wyrd_ingested_at` or carries a tenant column.
#[test]
fn every_builtin_has_stable_schema_fingerprint_and_physical_columns() {
    for definition in builtin_tables() {
        let fields = (definition.arrow_fields)();
        let fingerprint = (definition.schema_fingerprint)();
        assert_ne!(
            fingerprint, [0; 32],
            "{}.{}",
            definition.namespace, definition.name
        );
        assert_eq!(fingerprint, fingerprint_fields(&fields));
        let schema = (definition.schema)();
        assert!(schema.field_with_name(WYRD_INGESTED_AT).is_ok());
        assert!(schema.field_with_name("data_tenant_id").is_err());
    }
}

/// Every built-in matches the storage ledger: its pinned time column is a
/// non-null zoned timestamp, partitioned alone at the ledger granularity;
/// attributable tables sort environment, Service name, and Service version
/// nulls first, then time newest first, while audit sorts on time alone;
/// each Bloom default is exactly the ledger's; and every table declares
/// the six shared dimensions once.
///
/// # Panics
///
/// Panics when a built-in drifts from its ledger row.
/// Expected sort keys and Bloom columns for a non-tracking built-in table.
fn expected_builtin_sort_and_blooms(
    namespace: &str,
    name: &str,
    column: &str,
    lookup: &[&str],
) -> (Vec<SortKeyWire>, Vec<String>) {
    const ATTRIBUTION: [&str; 5] = [
        "service_name",
        "subject_name",
        "workload_card_uid",
        "subject_card_uid",
        "run_id",
    ];
    let usage = name == "usage_hourly";
    let storage_hourly = name == "storage_hourly";
    let audit = matches!(name, "audit_log" | "query_profiles" | "destination_tests");
    let sort = if usage {
        vec![sort_asc(column), sort_asc("source")]
    } else if storage_hourly {
        vec![sort_asc(column), sort_asc("origin")]
    } else if namespace == "github" {
        vec![
            sort_asc("host"),
            sort_asc("repository_id"),
            sort_asc("pr_number"),
            sort_desc(column),
            sort_desc("generation"),
        ]
    } else if audit {
        vec![sort_desc(column)]
    } else {
        vec![
            sort_asc_nulls_first("deployment_environment"),
            sort_asc_nulls_first("service_name"),
            sort_asc_nulls_first("service_version"),
            sort_desc(column),
        ]
    };
    let blooms: Vec<String> =
        if usage || storage_hourly || matches!(name, "query_profiles" | "destination_tests") {
            lookup.iter().map(|s| (*s).to_owned()).collect()
        } else if audit {
            [
                "sub_principal_id",
                "act_principal_id",
                "wyrd_request_id",
                "resource",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect()
        } else {
            ATTRIBUTION
                .iter()
                .chain(lookup)
                .map(|s| (*s).to_owned())
                .collect()
        };
    (sort, blooms)
}

#[test]
fn every_builtin_partitions_and_sorts_on_its_time_column() {
    let otlp_instant = DataType::Timestamp(ArrowTimeUnit::Nanosecond, Some("+00:00".into()));
    for definition in builtin_tables() {
        let fqn = format!("bifrost.{}.{}", definition.namespace, definition.name);
        let (column, transform, lookup) =
            builtin_layout_ledger(definition.namespace, definition.name, &fqn);
        let usage = definition.name == "usage_hourly";
        let storage_hourly = definition.name == "storage_hourly";
        // Tracking sorts and Blooms are their own approved layouts, pinned
        // by `tables::experiments`' layout test.
        let tracking = definition.namespace == "experiments";
        let declared = (definition.physical_layout)();
        assert_eq!(declared.time_column.as_deref(), Some(column), "{fqn}");
        assert_eq!(
            declared.partition_by,
            vec![PartitionFieldWire::new(column, transform)],
            "{fqn} partitions only on its time column"
        );
        let (sort, blooms) =
            expected_builtin_sort_and_blooms(definition.namespace, definition.name, column, lookup);
        if !tracking {
            assert_eq!(declared.sort_keys, sort, "{fqn} sort keys");
            assert_eq!(declared.bloom_columns, blooms, "{fqn} Bloom defaults");
        }
        let schema = (definition.schema)();
        if usage || storage_hourly {
            for dimension in SHARED_DIMENSIONS {
                assert!(
                    schema
                        .fields()
                        .iter()
                        .all(|field| field.name() != dimension),
                    "{fqn} declares no {dimension}"
                );
            }
        } else {
            assert_shared_dimensions(&schema, &fqn);
        }
        let field = schema
            .field_with_name(column)
            .unwrap_or_else(|_| panic!("{fqn} has its time column {column}"));
        assert!(!field.is_nullable(), "{fqn}.{column} is non-null");
        assert!(
            crate::catalog::TimePrecision::of(field.data_type()).is_some(),
            "{fqn}.{column} is a µs or ns timestamp"
        );
        if definition.namespace == "traces"
            || definition.namespace == "metrics"
            || definition.namespace == "logs"
        {
            assert_eq!(field.data_type(), &otlp_instant, "{fqn}.{column}");
        }
        let resolved =
            crate::catalog::layout::PhysicalLayout::resolve(&fqn, &schema, Some(&declared))
                .unwrap_or_else(|error| panic!("{fqn} resolves: {error}"));
        assert_eq!(resolved.time_column(), column, "{fqn}");
    }
}

use super::expiration_tests::builtin_layout_ledger;

/// Asserts `schema` declares each shared dimension exactly once as a
/// nullable `Utf8` column.
///
/// # Panics
///
/// Panics when a shared dimension is missing, repeated, mistyped, or
/// required; `fqn` names the table.
fn assert_shared_dimensions(schema: &Schema, fqn: &str) {
    for dimension in SHARED_DIMENSIONS {
        let declared: Vec<_> = schema
            .fields()
            .iter()
            .filter(|field| field.name() == dimension)
            .collect();
        assert_eq!(declared.len(), 1, "{fqn} declares {dimension} once");
        assert_eq!(
            declared[0].data_type(),
            &DataType::Utf8,
            "{fqn}.{dimension}"
        );
        assert!(declared[0].is_nullable(), "{fqn}.{dimension} is nullable");
    }
}

/// One verification table's complete approved physical contract.
struct VerificationContract {
    /// The Bifrost namespace, e.g. `drift`.
    namespace: &'static str,
    /// The table name within `namespace`.
    name: &'static str,
    /// Authored columns in their exact declared order.
    columns: Vec<Field>,
    /// The table's complete default Bloom set.
    blooms: &'static [&'static str],
}

/// The approved contract for every verification table.
fn verification_contracts() -> Vec<VerificationContract> {
    vec![
        drift_observations_contract(),
        verification_results_contract(),
        verification_execution_inputs_contract(),
        verification_execution_outputs_contract(),
        verification_execution_events_contract(),
        verification_evidence_contract(),
        verification_approvals_contract(),
        verification_deliveries_contract(),
        verification_execution_history_contract(),
        verification_executions_contract(),
    ]
}

/// The approved contract for `drift.observations`.
fn drift_observations_contract() -> VerificationContract {
    VerificationContract {
        namespace: "drift",
        name: "observations",
        columns: vec![
            utf8("record_id", false),
            utf8("series", false),
            float64("num_value", true),
            utf8("str_value", true),
            utf8("session_id", true),
            ts_us_utc("created_at", false),
            utf8("service_name", true),
            utf8("service_version", true),
            utf8("deployment_environment", true),
            utf8("subject_kind", true),
            utf8("subject_name", true),
            utf8("subject_version", true),
        ],
        blooms: &[
            "service_name",
            "subject_name",
            WORKLOAD_CARD_UID,
            SUBJECT_CARD_UID,
            RUN_ID,
            "series",
        ],
    }
}

/// The approved contract for `verification.execution_inputs`.
fn verification_execution_inputs_contract() -> VerificationContract {
    VerificationContract {
        namespace: "verification",
        name: "execution_inputs",
        columns: vec![
            utf8("execution_id", false),
            utf8("verifier_card_uid", false),
            utf8("binding_id", true),
            utf8("group_id", true),
            utf8("origin", false),
            boolean("queue_execution", false),
            variant_field("inputs", false),
            variant_field("activation", true),
            ts_us_utc("recorded_at", false),
            utf8("service_name", true),
            utf8("service_version", true),
            utf8("deployment_environment", true),
            utf8("subject_kind", true),
            utf8("subject_name", true),
            utf8("subject_version", true),
        ],
        blooms: &[
            "service_name",
            "subject_name",
            WORKLOAD_CARD_UID,
            SUBJECT_CARD_UID,
            RUN_ID,
            "execution_id",
            "verifier_card_uid",
            "binding_id",
            "group_id",
        ],
    }
}

/// The approved contract for `verification.execution_outputs`.
fn verification_execution_outputs_contract() -> VerificationContract {
    VerificationContract {
        namespace: "verification",
        name: "execution_outputs",
        columns: vec![
            utf8("result_id", false),
            utf8("execution_id", false),
            ts_us_utc("ended_at", false),
            variant_field("output", false),
            utf8("service_name", true),
            utf8("service_version", true),
            utf8("deployment_environment", true),
            utf8("subject_kind", true),
            utf8("subject_name", true),
            utf8("subject_version", true),
        ],
        blooms: &[
            "service_name",
            "subject_name",
            WORKLOAD_CARD_UID,
            SUBJECT_CARD_UID,
            RUN_ID,
            "result_id",
            "execution_id",
        ],
    }
}

/// The approved contract for `verification.execution_events`.
fn verification_execution_events_contract() -> VerificationContract {
    VerificationContract {
        namespace: "verification",
        name: "execution_events",
        columns: vec![
            utf8("event_id", false),
            utf8("execution_id", false),
            int64("sequence", false),
            utf8("event", false),
            utf8("status", true),
            utf8("verifier_card_uid", false),
            utf8("step_id", true),
            int64("item_index", true),
            int64("iteration_index", true),
            int64("attempt", true),
            utf8("publication_name", true),
            utf8("publication_kind", true),
            int64("size_bytes", true),
            int64("file_count", true),
            utf8("sha256", true),
            utf8("reason", true),
            variant_field("value", true),
            ts_us_utc("occurred_at", false),
            utf8("service_name", true),
            utf8("service_version", true),
            utf8("deployment_environment", true),
            utf8("subject_kind", true),
            utf8("subject_name", true),
            utf8("subject_version", true),
        ],
        blooms: &[
            "service_name",
            "subject_name",
            WORKLOAD_CARD_UID,
            SUBJECT_CARD_UID,
            RUN_ID,
            "event_id",
            "execution_id",
            "verifier_card_uid",
        ],
    }
}

/// The approved contract for `verification.evidence`.
fn verification_evidence_contract() -> VerificationContract {
    VerificationContract {
        namespace: "verification",
        name: "evidence",
        columns: vec![
            utf8("evidence_id", false),
            utf8("host", false),
            utf8("repository_id", false),
            utf8("commit", false),
            utf8("input", false),
            utf8("verifier_card_uid", false),
            utf8("sha256", false),
            variant_field("value", false),
            ts_us_utc("recorded_at", false),
            utf8("service_name", true),
            utf8("service_version", true),
            utf8("deployment_environment", true),
            utf8("subject_kind", true),
            utf8("subject_name", true),
            utf8("subject_version", true),
        ],
        blooms: &[
            "service_name",
            "subject_name",
            WORKLOAD_CARD_UID,
            SUBJECT_CARD_UID,
            RUN_ID,
            "evidence_id",
            "commit",
            "verifier_card_uid",
        ],
    }
}

/// The approved contract for `verification.approvals`.
fn verification_approvals_contract() -> VerificationContract {
    VerificationContract {
        namespace: "verification",
        name: "approvals",
        columns: vec![
            utf8("approval_id", false),
            utf8("execution_id", false),
            utf8("verifier_card_uid", false),
            utf8("decision", false),
            utf8("actor_id", false),
            utf8("reason", true),
            ts_us_utc("decided_at", false),
            utf8("service_name", true),
            utf8("service_version", true),
            utf8("deployment_environment", true),
            utf8("subject_kind", true),
            utf8("subject_name", true),
            utf8("subject_version", true),
        ],
        blooms: &[
            "service_name",
            "subject_name",
            WORKLOAD_CARD_UID,
            SUBJECT_CARD_UID,
            RUN_ID,
            "approval_id",
            "execution_id",
        ],
    }
}

/// The approved contract for `verification.deliveries`.
fn verification_deliveries_contract() -> VerificationContract {
    VerificationContract {
        namespace: "verification",
        name: "deliveries",
        columns: vec![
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
            utf8("service_name", true),
            utf8("service_version", true),
            utf8("deployment_environment", true),
            utf8("subject_kind", true),
            utf8("subject_name", true),
            utf8("subject_version", true),
        ],
        blooms: &[
            "service_name",
            "subject_name",
            WORKLOAD_CARD_UID,
            SUBJECT_CARD_UID,
            RUN_ID,
            "dispatch_id",
            "execution_id",
            "destination_id",
        ],
    }
}

/// The approved contract for `verification.execution_history`.
fn verification_execution_history_contract() -> VerificationContract {
    VerificationContract {
        namespace: "verification",
        name: "execution_history",
        columns: crate::tables::with_shared_dimensions(vec![
            utf8("execution_id", false),
            ts_us_utc("admission_at", false),
            utf8("kind", false),
            int64("format", false),
            int64("sequence", false),
            utf8("digest", false),
            utf8("predecessor_digest", true),
            utf8("input_digest", true),
            int64("facts", false),
            int64("ordinal", false),
            int64("frames", false),
            Field::new("data", DataType::LargeBinary, false),
        ]),
        blooms: &["execution_id"],
    }
}

/// The approved contract for `verification.executions`.
fn verification_executions_contract() -> VerificationContract {
    VerificationContract {
        namespace: "verification",
        name: "executions",
        columns: vec![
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
            utf8("service_name", true),
            utf8("service_version", true),
            utf8("deployment_environment", true),
            utf8("subject_kind", true),
            utf8("subject_name", true),
            utf8("subject_version", true),
        ],
        blooms: &[
            "execution_id",
            "result_id",
            "verifier_card_uid",
            "binding_id",
            "group_id",
            SUBJECT_CARD_UID,
            RUN_ID,
        ],
    }
}

/// The execution tables an isolated store creates are not built-ins of an
/// ordinary one, and cluster an execution's rows inside its admission day.
///
/// # Panics
/// Panics when an ordinary store would create one, or its clustering drifts.
#[test]
fn prospective_tables_stay_out_of_the_inventory() {
    let clusters = [
        ("execution_history", ["execution_id", "sequence"]),
        ("executions", ["admission_at", "execution_id"]),
    ];
    for (definition, (name, cluster)) in PROSPECTIVE_TABLES.iter().zip(clusters) {
        assert_eq!(definition.name, name);
        assert!(!builtin_fqns().contains(&format!("bifrost.verification.{name}")));
        let layout = (definition.physical_layout)();
        assert_eq!(
            layout.time_column.as_deref(),
            Some("admission_at"),
            "{name}"
        );
        assert_eq!(layout.sort_keys, cluster.map(sort_asc), "{name}");
    }
}

/// The approved contract for `verification.results`, the payload-free
/// result summary.
fn verification_results_contract() -> VerificationContract {
    VerificationContract {
        namespace: "verification",
        name: "results",
        columns: vec![
            utf8("result_id", false),
            utf8("execution_id", false),
            utf8("execution_status", false),
            utf8("verdict", false),
            utf8("verifier_version", false),
            utf8("verifier_card_uid", false),
            utf8("binding_id", true),
            utf8("group_id", true),
            utf8("trigger_identity", true),
            ts_us_utc("window_start", true),
            ts_us_utc("window_end", true),
            ts_us_utc("started_at", false),
            ts_us_utc("ended_at", false),
            utf8("service_name", true),
            utf8("service_version", true),
            utf8("deployment_environment", true),
            utf8("subject_kind", true),
            utf8("subject_name", true),
            utf8("subject_version", true),
        ],
        blooms: &[
            "service_name",
            "subject_name",
            WORKLOAD_CARD_UID,
            SUBJECT_CARD_UID,
            RUN_ID,
            "result_id",
            "execution_id",
            "verifier_card_uid",
            "binding_id",
            "group_id",
        ],
    }
}

/// The managed envelope Bifrost appends after a verification table's
/// authored columns, in physical order.
///
/// This is the seven-field envelope the Bifrost design fixes for every
/// table: nullable `workload_card_uid`, `subject_card_uid`, and `run_id`,
/// the required `sub_principal_id`/`act_principal_id` pair, and the
/// required request and ingestion-time columns. The tenant is a property of
/// the physical table and of each Parquet footer, never a row column, and
/// Bifrost stamps no per-row position.
fn verification_managed_envelope() -> Vec<Field> {
    vec![
        utf8(WORKLOAD_CARD_UID, true),
        utf8(SUBJECT_CARD_UID, true),
        utf8(RUN_ID, true),
        utf8(SUB_PRINCIPAL_ID, false),
        utf8(ACT_PRINCIPAL_ID, false),
        utf8(wyrd_spec::vala::WYRD_REQUEST_ID, false),
        ts_us_utc(WYRD_INGESTED_AT, false),
        Field::new(
            wyrd_spec::vala::WYRD_ROW_ID,
            DataType::FixedSizeBinary(16),
            false,
        ),
    ]
}

/// The verification tables carry exactly their approved physical
/// contract: authored columns, the appended managed envelope, order, types,
/// nullability, daily partition, and the resolved
/// Bloom-column union.
///
/// These schemas are a published contract — three SDKs project rows into
/// them and dashboards query them — so a reordered, retyped, renamed, or
/// newly nullable column is a breaking change rather than an
/// implementation detail. Pinning the whole physical list here, including
/// the shared dimensions and the Variant payloads, is what makes that break
/// fail in this crate instead of at a caller's insert.
///
/// # Panics
///
/// Panics when any verification table drifts from that contract.
#[test]
fn verification_tables_match_their_approved_schemas() {
    for contract in verification_contracts() {
        let VerificationContract {
            namespace,
            name,
            columns,
            blooms,
        } = contract;
        let definition = builtin_table(namespace, name)
            .unwrap_or_else(|| panic!("bifrost.{namespace}.{name} is a registered built-in"));
        assert_eq!(
            (definition.arrow_fields)(),
            columns,
            "bifrost.{namespace}.{name} authored columns, order, types, and nullability"
        );
        let mut physical = columns.clone();
        physical.extend(verification_managed_envelope());
        assert_eq!(
            (definition.schema)()
                .fields()
                .iter()
                .map(|field| field.as_ref().clone())
                .collect::<Vec<_>>(),
            physical,
            "bifrost.{namespace}.{name} complete physical schema"
        );

        let layout = (definition.physical_layout)();
        assert_eq!(
            crate::catalog::TimeAxis::of_wire(&layout).granularity(),
            crate::catalog::layout::TimeGranularity::Day,
            "bifrost.{namespace}.{name} partitions by UTC day"
        );
        let canonical = crate::catalog::layout::PhysicalLayout::resolve(
            &format!("bifrost.{namespace}.{name}"),
            &(definition.schema)(),
            Some(&layout),
        )
        .expect("verification layout resolves");
        assert_eq!(
            canonical.bloom_columns(),
            blooms.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>(),
            "bifrost.{namespace}.{name} resolves exactly its declared Bloom set"
        );
    }
}

/// A raw observation names its subject Card and never a Verifier, a
/// binding, or a user-authored correlation column.
///
/// `drift_ref` is the retired Verifier pointer, and
/// the workload, subject, and Run columns are managed correlation. Any of
/// them reappearing as an authored payload column would let one raw input
/// be attributed to, or duplicated per, a Verifier binding.
///
/// # Panics
///
/// Panics when the observation table authors a forbidden column.
#[test]
fn observation_tables_author_no_verifier_or_correlation_columns() {
    for (namespace, forbidden) in [(
        "drift",
        ["drift_ref", RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID],
    )] {
        let authored: Vec<String> = (builtin_table(namespace, "observations")
            .expect("observation table")
            .arrow_fields)()
        .iter()
        .map(|field| field.name().clone())
        .collect();
        for column in forbidden {
            assert!(
                !authored.iter().any(|name| name == column),
                "bifrost.{namespace}.observations authors no {column}: {authored:?}"
            );
        }
    }
}

/// Every built-in declares a layout that resolves through the one entry
/// point a caller uses and is a fixed point of resolution. The dynamic
/// declaration matrix is owned by `catalog::layout`.
#[test]
fn physical_layout_contract_all_builtins() {
    assert_builtin_layouts_are_canonical_fixed_points();
}

/// Proves every built-in table declares a layout that resolves and is a
/// fixed point of resolution.
///
/// Each built-in must resolve through the same
/// [`crate::catalog::layout::PhysicalLayout::resolve`] entry point a caller
/// uses, resolve exactly its declared Bloom set, and name only columns
/// that exist. Re-resolving the stored wire form must reproduce it byte
/// for byte.
///
/// # Panics
///
/// Panics when any built-in violates one of those invariants.
fn assert_builtin_layouts_are_canonical_fixed_points() {
    for definition in builtin_tables() {
        let fqn = format!("bifrost.{}.{}", definition.namespace, definition.name);
        let schema = (definition.schema)();
        let declared = (definition.physical_layout)();
        let canonical =
            crate::catalog::layout::PhysicalLayout::resolve(&fqn, &schema, Some(&declared))
                .unwrap_or_else(|error| panic!("{fqn} declares a canonical layout: {error}"));

        assert_eq!(
            canonical.time_axis(),
            crate::catalog::TimeAxis::of_wire(&declared),
            "{fqn} partitions at its declared granularity"
        );
        // Nothing is injected: the canonical order is exactly what the
        // built-in declared, in its declared order.
        assert_eq!(
            canonical
                .sort_keys()
                .iter()
                .map(|key| key.column().to_owned())
                .collect::<Vec<_>>(),
            declared
                .sort_keys
                .iter()
                .map(|key| key.column.clone())
                .collect::<Vec<_>>(),
            "{fqn} canonical sort order must equal its declaration"
        );
        assert_eq!(
            canonical.bloom_columns(),
            declared.bloom_columns.as_slice(),
            "{fqn} resolves exactly its declared Bloom set"
        );
        for key in canonical.sort_keys() {
            assert!(
                schema.field_with_name(key.column()).is_ok(),
                "{fqn} sort column {} is absent from its schema",
                key.column()
            );
        }
        // Resolution is a fixed point: the stored form of a canonical
        // layout re-resolves to itself.
        let stored = canonical.to_wire();
        let round_tripped =
            crate::catalog::layout::PhysicalLayout::from_stored_wire(&fqn, &schema, &stored)
                .unwrap_or_else(|error| panic!("{fqn} stored layout re-resolves: {error}"));
        assert_eq!(round_tripped.to_wire(), stored);
    }
}

/// One attribute entry used by the round-trip fixtures.
fn attribute(key: &str, value: Value) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
    }
}

/// One span carrying a nested event, a link, and an entity reference.
fn span_fixture() -> Vec<wyrd_tonic::otlp::trace::v1::ResourceSpans> {
    use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, span};
    vec![ResourceSpans {
        resource: Some(wyrd_tonic::otlp::resource::v1::Resource {
            attributes: vec![attribute(
                "service.name",
                Value::StringValue("wyrd".to_owned()),
            )],
            dropped_attributes_count: 0,
            entity_refs: Vec::new(),
        }),
        scope_spans: vec![ScopeSpans {
            scope: None,
            spans: vec![Span {
                trace_id: vec![1; 16],
                span_id: vec![2; 8],
                trace_state: String::new(),
                parent_span_id: Vec::new(),
                flags: 0,
                name: "round-trip".to_owned(),
                kind: span::SpanKind::Internal as i32,
                start_time_unix_nano: 1,
                end_time_unix_nano: 2,
                attributes: vec![attribute("k", Value::IntValue(1))],
                dropped_attributes_count: 0,
                events: vec![span::Event {
                    time_unix_nano: 1,
                    name: "event".to_owned(),
                    attributes: Vec::new(),
                    dropped_attributes_count: 0,
                }],
                dropped_events_count: 0,
                links: vec![span::Link {
                    trace_id: vec![3; 16],
                    span_id: vec![4; 8],
                    trace_state: String::new(),
                    attributes: Vec::new(),
                    dropped_attributes_count: 0,
                    flags: 0,
                }],
                dropped_links_count: 0,
                status: None,
            }],
            schema_url: String::new(),
        }],
        schema_url: String::new(),
    }]
}

/// One log record carrying a body and an attribute payload.
fn log_fixture() -> Vec<wyrd_tonic::otlp::logs::v1::ResourceLogs> {
    use wyrd_tonic::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    vec![ResourceLogs {
        resource: None,
        scope_logs: vec![ScopeLogs {
            scope: None,
            log_records: vec![LogRecord {
                body: Some(AnyValue {
                    value: Some(Value::StringValue("round-trip".to_owned())),
                }),
                attributes: vec![attribute("k", Value::BoolValue(true))],
                ..LogRecord::default()
            }],
            schema_url: String::new(),
        }],
        schema_url: String::new(),
    }]
}

/// One histogram point carrying nested buckets and bounds.
fn metric_fixture() -> Vec<wyrd_tonic::otlp::metrics::v1::ResourceMetrics> {
    use wyrd_tonic::otlp::metrics::v1::{
        Histogram, HistogramDataPoint, Metric, ResourceMetrics, ScopeMetrics, metric,
    };
    vec![ResourceMetrics {
        resource: None,
        scope_metrics: vec![ScopeMetrics {
            scope: None,
            metrics: vec![Metric {
                name: "round.trip".to_owned(),
                description: String::new(),
                unit: String::new(),
                metadata: Vec::new(),
                data: Some(metric::Data::Histogram(Histogram {
                    data_points: vec![HistogramDataPoint {
                        attributes: Vec::new(),
                        start_time_unix_nano: 1,
                        time_unix_nano: 2,
                        count: 3,
                        sum: Some(1.0),
                        bucket_counts: vec![1, 2],
                        explicit_bounds: vec![0.5],
                        exemplars: Vec::new(),
                        flags: 0,
                        min: None,
                        max: None,
                    }],
                    aggregation_temporality: 1,
                })),
            }],
            schema_url: String::new(),
        }],
        schema_url: String::new(),
    }]
}

/// The four resource shapes the promotion test repeats on every signal:
/// absent, present but empty, final-occurrence and wrong-type edges, and
/// correctly typed values with an older environment key.
fn promotion_resources() -> [Option<wyrd_tonic::otlp::resource::v1::Resource>; 4] {
    let resource = |attributes| {
        Some(wyrd_tonic::otlp::resource::v1::Resource {
            attributes,
            dropped_attributes_count: 0,
            entity_refs: Vec::new(),
        })
    };
    let text = |value: &str| Value::StringValue(value.to_owned());
    [
        None,
        resource(Vec::new()),
        resource(vec![
            attribute("service.namespace", text("first")),
            attribute("service.namespace", text("final")),
            attribute("service.instance.id", text("pod-1")),
            attribute("service.instance.id", Value::IntValue(9)),
            attribute("process.pid", text("42")),
            attribute("telemetry.sdk.name", text("")),
            attribute("telemetry.sdk.language", Value::BoolValue(true)),
        ]),
        resource(vec![
            attribute("service.instance.id", text("pod-2")),
            attribute("process.pid", Value::IntValue(9_007_199_254_740_993)),
            attribute("telemetry.sdk.name", text("opentelemetry")),
            attribute("telemetry.sdk.language", text("python")),
            attribute("telemetry.sdk.version", text("1.38.0")),
            attribute("deployment.environment.name", Value::IntValue(1)),
            attribute("deployment.environment", text("staging")),
        ]),
    ]
}

/// Assert one signal batch's promoted resource columns for the four
/// [`promotion_resources`] rows, in order.
///
/// # Panics
///
/// Panics when a presence bit, promoted value, or retained raw attribute
/// differs from the final typed occurrence.
fn assert_resource_promotions(batch: &RecordBatch, signal: &str) {
    let text = |name: &str| -> Vec<Option<String>> {
        let values = batch
            .column_by_name(name)
            .and_then(|column| column.as_any().downcast_ref::<StringArray>())
            .unwrap_or_else(|| panic!("{signal} has text column {name}"));
        (0..values.len())
            .map(|row| values.is_valid(row).then(|| values.value(row).to_owned()))
            .collect()
    };
    let owned = |values: [Option<&str>; 4]| values.map(|value| value.map(str::to_owned));
    assert_eq!(batch.num_rows(), 4, "{signal} accepts every resource shape");
    let present = batch
        .column_by_name("resource_present")
        .and_then(|column| column.as_any().downcast_ref::<BooleanArray>())
        .expect("resource presence");
    assert_eq!(
        (0..4).map(|row| present.value(row)).collect::<Vec<_>>(),
        [false, true, true, true],
        "{signal} keeps absent apart from present-empty"
    );
    for (name, expected) in [
        ("service_namespace", [None, None, Some("final"), None]),
        ("service_instance_id", [None, None, None, Some("pod-2")]),
        (
            "telemetry_sdk_name",
            [None, None, Some(""), Some("opentelemetry")],
        ),
        ("telemetry_sdk_language", [None, None, None, Some("python")]),
        ("telemetry_sdk_version", [None, None, None, Some("1.38.0")]),
        (
            "deployment_environment",
            [None, None, None, Some("staging")],
        ),
        ("subject_kind", [None; 4]),
        ("subject_name", [None; 4]),
        ("subject_version", [None; 4]),
    ] {
        assert_eq!(text(name), owned(expected), "{signal} {name}");
    }
    let pid = batch
        .column_by_name("process_pid")
        .and_then(|column| column.as_any().downcast_ref::<Int64Array>())
        .expect("process_pid is Int64");
    assert_eq!(
        (0..4)
            .map(|row| pid.is_valid(row).then(|| pid.value(row)))
            .collect::<Vec<_>>(),
        [None, None, None, Some(9_007_199_254_740_993)],
        "{signal} promotes only an integer pid, exactly"
    );
    let raw = batch
        .column_by_name("resource_attributes")
        .expect("resource attributes");
    let raw =
        |row| wyrd_queue::variant::variant_cell_to_json(raw.as_ref(), row).expect("raw decodes");
    assert_eq!(raw(1), serde_json::json!({}));
    assert_eq!(raw(2)["service.instance.id"], serde_json::json!(9));
    assert_eq!(raw(2)["process.pid"], serde_json::json!("42"));
    assert_eq!(raw(3)["deployment.environment.name"], serde_json::json!(1));
    assert_eq!(
        raw(3)["deployment.environment"],
        serde_json::json!("staging")
    );
}

/// Every signal promotes the same final typed resource values and keeps
/// the raw attributes, and each ledger has its approved width.
///
/// # Panics
///
/// Panics when a promotion parses, stringifies, or reads an earlier
/// occurrence, when absent and present-empty resources merge, when a raw
/// value is lost, or when a signal's complete column count differs.
#[test]
fn resource_promotions_preserve_final_typed_values() {
    let [spans, logs, metrics] = promotion_batches();
    assert_resource_promotions(&spans, "spans");
    assert_resource_promotions(&logs, "logs");
    assert_resource_promotions(&metrics, "metrics");

    for (fields, width) in [
        (traces::spans::SPAN_FIELDS, 66),
        (logs::records::LOG_FIELDS, 47),
        (metrics::points::METRIC_FIELDS, 60),
    ] {
        assert_eq!(
            managed_columns::canonical_physical_fields(fields).len(),
            width
        );
    }
}

/// The span, log, and metric batches projected from every
/// [`promotion_resources`] shape, with correlation columns.
///
/// # Panics
///
/// Panics when a fixture does not project.
fn promotion_batches() -> [RecordBatch; 3] {
    let resources = promotion_resources();
    let template = span_fixture().remove(0);
    let spans: Vec<_> = resources
        .iter()
        .cloned()
        .map(|resource| wyrd_tonic::otlp::trace::v1::ResourceSpans {
            resource,
            ..template.clone()
        })
        .collect();
    let template = log_fixture().remove(0);
    let logs: Vec<_> = resources
        .iter()
        .cloned()
        .map(|resource| wyrd_tonic::otlp::logs::v1::ResourceLogs {
            resource,
            ..template.clone()
        })
        .collect();
    let template = metric_fixture().remove(0);
    let metrics: Vec<_> = resources
        .iter()
        .cloned()
        .map(|resource| wyrd_tonic::otlp::metrics::v1::ResourceMetrics {
            resource,
            ..template.clone()
        })
        .collect();
    [
        traces::project_resource_spans(&spans, None, usize::MAX)
            .expect("spans project")
            .0,
        logs::project_resource_logs(&logs, None, usize::MAX)
            .expect("logs project")
            .0,
        metrics::project_resource_metrics(&metrics, None, usize::MAX)
            .expect("metrics project")
            .0,
    ]
}

/// Every OTLP table's rows, nanosecond instants and 16-byte ids
/// included, round-trip through a sealed Vortex run unchanged.
///
/// # Panics
///
/// Panics when a table's batch does not write, open, or decode back to
/// the rows written.
#[test]
fn otlp_rows_round_trip_through_a_sealed_vortex_run() {
    let directory = tempfile::tempdir().expect("run directory");
    for (name, batch) in ["spans", "logs", "metrics"]
        .into_iter()
        .zip(promotion_batches())
    {
        let registered = iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&batch.schema())
            .expect("the batch has an Iceberg projection");
        let stamped = stamp_registered_field_ids(&batch, &registered).expect("the batch stamps");
        let path = directory.path().join(format!("{name}.vortex"));
        std::fs::write(
            &path,
            crate::vortex::tests::write_sealed(&stamped, &[], wyrd_spec::DataTenantId::new_v7()),
        )
        .expect("the run is stored");
        let decoded: Vec<RecordBatch> = crate::vortex::SealedRun::open_recovered(&path)
            .expect("the run opens")
            .into_batches(None, 8192)
            .expect("the run decodes")
            .collect::<Result<_, _>>()
            .expect("every batch decodes");
        let decoded = arrow::compute::concat_batches(&stamped.schema(), &decoded)
            .expect("decoded batches share the sealed schema");
        assert_eq!(decoded, stamped, "{name} rows round-trip");
    }
}

/// Replace every row of `name` with a value no source field derives.
///
/// # Panics
///
/// Panics when the column is missing or of an unforgeable type.
fn forged(batch: &RecordBatch, name: &str) -> RecordBatch {
    let index = batch.schema().index_of(name).expect("the column exists");
    let rows = batch.num_rows();
    let column = batch.column(index);
    let forged: ArrayRef = match column.data_type() {
        DataType::Utf8 => Arc::new(StringArray::from(vec![Some("forged"); rows])),
        DataType::Int64 => Arc::new(Int64Array::from(vec![424_242_i64; rows])),
        DataType::Boolean => Arc::new(
            arrow::compute::not(
                column
                    .as_any()
                    .downcast_ref::<BooleanArray>()
                    .expect("bool"),
            )
            .expect("negation"),
        ),
        other => panic!("{name} has unforgeable type {other}"),
    };
    let mut columns = batch.columns().to_vec();
    columns[index] = forged;
    RecordBatch::try_new(batch.schema(), columns).expect("the forged batch assembles")
}

/// A native canonical signal batch is accepted only when every derived
/// column equals what the projection derives from the row's own source
/// fields; one forged filter value refuses the whole batch, and a
/// wrongly typed `GenAI` source refuses as it rejects an OTLP span.
///
/// # Panics
///
/// Panics when a projected batch is refused, a forged derived column is
/// accepted, or a refusal is not the catalogued schema-parse error.
#[test]
fn native_canonical_signals_refuse_forged_derivations() {
    let resource = [
        "service_name",
        "service_version",
        "deployment_environment",
        "service_namespace",
        "service_instance_id",
        "process_pid",
        "telemetry_sdk_name",
        "telemetry_sdk_language",
        "telemetry_sdk_version",
        "subject_kind",
        "subject_name",
        "subject_version",
    ];
    let span_only = [
        "duration_nano",
        "gen_ai_operation_name",
        "gen_ai_provider_name",
        "gen_ai_request_model",
        "gen_ai_conversation_id",
        "gen_ai_usage_input_tokens",
        "gen_ai_usage_output_tokens",
        "http_request_method",
        "http_route",
        "http_response_status_code",
        "url_full",
        "url_path",
        "url_query",
        "exception_type",
        "exception_message",
        "exception_stacktrace",
        "is_exception",
    ];
    let log_only = [
        "exception_type",
        "exception_message",
        "exception_stacktrace",
        "is_exception",
    ];
    let [spans, logs, metrics] = promotion_batches();
    for (signal, batch, validate, derived) in [
        (
            "spans",
            spans,
            traces::SpansTable::CANONICAL_VALIDATOR,
            [&resource[..], &span_only[..]].concat(),
        ),
        (
            "logs",
            logs,
            logs::records::RecordsTable::CANONICAL_VALIDATOR,
            [&resource[..], &log_only[..]].concat(),
        ),
        (
            "metrics",
            metrics,
            metrics::points::PointsTable::CANONICAL_VALIDATOR,
            resource.to_vec(),
        ),
    ] {
        let native = signal::without_correlation_columns(&batch).expect("user block");
        validate(&native).unwrap_or_else(|error| panic!("{signal} projection is native: {error}"));
        for name in derived {
            let refusal = validate(&forged(&native, name))
                .err()
                .unwrap_or_else(|| panic!("{signal} refuses a forged {name}"));
            assert!(
                matches!(&refusal, BifrostError::SchemaParse { detail } if detail.contains(name)),
                "{signal} {name} refusal names the column: {refusal:?}"
            );
        }
    }

    let [spans, ..] = promotion_batches();
    let native = signal::without_correlation_columns(&spans).expect("user block");
    let index = native.schema().index_of("attributes").expect("attributes");
    let wrong = signal::attributes_variant(
        "attributes",
        &[attribute("gen_ai.operation.name", Value::IntValue(5))],
    )
    .expect("encodes");
    let mut columns = native.columns().to_vec();
    columns[index] = signal::variant_column(std::iter::repeat_n(Some(&wrong), native.num_rows()));
    let wrongly_typed = RecordBatch::try_new(native.schema(), columns).expect("assembles");
    let refusal = (traces::SpansTable::CANONICAL_VALIDATOR)(&wrongly_typed)
        .expect_err("a wrongly typed GenAI source refuses");
    assert!(
        matches!(&refusal, BifrostError::SchemaParse { detail } if detail.contains("gen_ai")),
        "{refusal:?}"
    );
}

/// A native log batch stores a string body once, in `body_text`: a string
/// in the `body` Variant, or a `body_text` beside a non-null `body`, is
/// refused, and a structured body alone is accepted.
///
/// # Panics
///
/// Panics when a duplicated body is accepted, a refusal is not the
/// catalogued schema-parse error naming `body`, or a canonical batch is
/// refused.
#[test]
fn native_logs_refuse_a_string_body_stored_twice() {
    let [_, logs, _] = promotion_batches();
    let native = signal::without_correlation_columns(&logs).expect("user block");
    let validate = logs::records::RecordsTable::CANONICAL_VALIDATOR;
    let with_body = |body: Value, text: Option<&str>| {
        let schema = native.schema();
        let rows = native.num_rows();
        let body =
            signal::any_value_variant("body", &AnyValue { value: Some(body) }).expect("encodes");
        let mut columns = native.columns().to_vec();
        columns[schema.index_of("body").expect("body")] =
            signal::variant_column(std::iter::repeat_n(Some(&body), rows));
        columns[schema.index_of("body_text").expect("body_text")] =
            Arc::new(StringArray::from(vec![text; rows]));
        RecordBatch::try_new(schema, columns).expect("assembles")
    };

    validate(&with_body(Value::IntValue(7), None)).expect("a structured body is canonical");
    for (case, batch) in [
        (
            "a string in body",
            with_body(Value::StringValue("twice".to_owned()), Some("twice")),
        ),
        (
            "body_text beside a body",
            with_body(Value::IntValue(7), Some("7")),
        ),
    ] {
        let refusal = validate(&batch)
            .err()
            .unwrap_or_else(|| panic!("{case} is refused"));
        assert!(
            matches!(&refusal, BifrostError::SchemaParse { detail } if detail.contains("body")),
            "{case}: {refusal:?}"
        );
    }
}

/// Assert two field lists have one exact Arrow layout.
///
/// Built-ins declare Iceberg's own Arrow form, so every storage leg must
/// return exactly the declared names, order, nullability, and types at
/// every depth. Metadata is ignored because it changes no buffer.
///
/// # Panics
///
/// Panics when any name, position, nullability, or type differs.
fn assert_same_layout(expected: &Fields, actual: &Fields, context: &str) {
    assert_eq!(
        crate::schema::SchemaFingerprint::from_arrow_schema_exact(&Schema::new(expected.clone())),
        crate::schema::SchemaFingerprint::from_arrow_schema_exact(&Schema::new(actual.clone())),
        "{context} keeps its exact layout: {expected:#?} became {actual:#?}"
    );
}

/// Round-trip one canonical batch through Arrow IPC and read it back.
///
/// # Panics
///
/// Panics when the batch cannot be written or read back.
fn ipc_round_trip(batch: &RecordBatch) -> RecordBatch {
    let mut buffer: Vec<u8> = Vec::new();
    let mut writer = arrow::ipc::writer::StreamWriter::try_new(&mut buffer, &batch.schema())
        .expect("canonical schema is IPC writable");
    writer
        .write(batch)
        .expect("canonical batch is IPC writable");
    writer.finish().expect("the IPC stream finishes");
    let mut reader = arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(buffer), None)
        .expect("the IPC stream is readable");
    reader
        .next()
        .expect("the IPC stream carries one batch")
        .expect("the IPC batch decodes")
}

/// Round-trip one canonical batch through Parquet and read it back.
///
/// # Panics
///
/// Panics when the batch cannot be written or read back.
fn parquet_round_trip(batch: &RecordBatch) -> RecordBatch {
    let mut buffer: Vec<u8> = Vec::new();
    let mut writer = parquet::arrow::ArrowWriter::try_new(&mut buffer, batch.schema(), None)
        .expect("canonical schema is Parquet writable");
    writer
        .write(batch)
        .expect("canonical batch is Parquet writable");
    writer.close().expect("the Parquet footer writes");
    let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
        bytes::Bytes::from(buffer),
    )
    .expect("the Parquet object is readable")
    .build()
    .expect("the Parquet reader builds");
    arrow::compute::concat_batches(
        &Arc::new(Schema::new(batch.schema().fields().clone())),
        &reader
            .map(|batch| batch.expect("the Parquet batch decodes"))
            .collect::<Vec<_>>(),
    )
    .expect("the Parquet batches concatenate")
}

/// Each OTLP projector charges its running output within a factor of two
/// of the batch it builds and refuses once the charge crosses its limit.
///
/// # Panics
///
/// Panics when a projector accepts output above half its actual size or
/// refuses a limit of twice its actual size.
#[test]
fn otlp_projectors_refuse_running_output_above_limit() {
    let project = |label: &str, limit: usize| match label {
        "spans" => crate::tables::traces::project_resource_spans(&span_fixture(), None, limit)
            .map(|(batch, _)| batch),
        "logs" => crate::tables::logs::project_resource_logs(&log_fixture(), None, limit)
            .map(|(batch, _)| batch),
        _ => crate::tables::metrics::project_resource_metrics(&metric_fixture(), None, limit)
            .map(|(batch, _)| batch),
    };
    for label in ["spans", "logs", "points"] {
        let actual =
            wyrd_queue::retained_bytes(&project(label, usize::MAX).expect("unbounded projection"))
                .expect("retained bytes");
        assert!(
            matches!(
                project(label, actual / 2),
                Err(TableError::OutputTooLarge { .. })
            ),
            "{label} refuses output above half its actual size"
        );
        project(label, actual * 2).expect("twice the actual output fits");
    }
}

/// The canonical schemas survive Arrow, IPC, Parquet, and Iceberg intact.
///
/// # Panics
///
/// Panics when a name, nested type, nullability, or value is lost by any
/// leg of the round trip.
#[test]
fn canonical_signal_schemas_round_trip_arrow_parquet_and_iceberg() {
    let (spans, _) =
        crate::tables::traces::project_resource_spans(&span_fixture(), None, usize::MAX)
            .expect("the span fixture projects");
    let (logs, _) = crate::tables::logs::project_resource_logs(&log_fixture(), None, usize::MAX)
        .expect("the log fixture projects");
    let (points, _) =
        crate::tables::metrics::project_resource_metrics(&metric_fixture(), None, usize::MAX)
            .expect("the metric fixture projects");

    for (label, projected) in [("spans", spans), ("logs", logs), ("points", points)] {
        // The appended correlation columns are Scribe's stamping contract,
        // not declared ledger fields, so the canonical identity round trip
        // reads the ledger projection.
        let batch = crate::tables::signal::without_correlation_columns(&projected)
            .expect("the correlation columns split off cleanly");
        let declared = batch.schema().fields().clone();
        assert!(batch.num_rows() > 0, "{label} fixture produces rows");

        let ipc = ipc_round_trip(&batch);
        assert_same_layout(&declared, ipc.schema().fields(), label);
        assert_eq!(ipc, batch, "{label} keeps every value through IPC");

        let parquet = parquet_round_trip(&batch);
        assert_same_layout(&declared, parquet.schema().fields(), label);
        assert_eq!(
            parquet.columns(),
            batch.columns(),
            "{label} keeps every value through Parquet"
        );

        let iceberg = iceberg_schema_for(&Schema::new(declared.clone()))
            .expect("the canonical schema converts to Iceberg");
        let restored = iceberg::arrow::schema_to_arrow_schema(&iceberg)
            .expect("the Iceberg schema converts back to Arrow");
        assert_same_layout(&declared, restored.fields(), label);
    }
}

/// No canonical physical schema, stamped or not, carries sensitivity
/// metadata at any depth, and each still fingerprints.
///
/// Sensitivity is a permission class the table definition owns: each
/// canonical table's sensitive payload columns are exactly its ledger's
/// sensitive declarations.
///
/// # Panics
///
/// Panics when any field or nested child of a canonical schema carries a
/// `wyrd:sensitive` entry, a schema does not fingerprint, or a table's
/// sensitive columns differ from its ledger's.
#[test]
fn canonical_schemas_do_not_carry_sensitivity_metadata() {
    /// Asserts `field` of `table`, and every nested child, carries no
    /// `wyrd:sensitive` metadata.
    ///
    /// # Panics
    ///
    /// Panics when `field` or any descendant carries that entry.
    fn assert_untagged(field: &Field, table: &str) {
        assert!(
            !field.metadata().contains_key("wyrd:sensitive"),
            "{table}.{} carries sensitivity metadata",
            field.name()
        );
        for child in child_fields(field.data_type()).iter().flatten() {
            assert_untagged(child, table);
        }
    }

    for (namespace, name) in [
        ("traces", "spans"),
        ("logs", "records"),
        ("metrics", "points"),
    ] {
        let definition = builtin_table(namespace, name).expect("canonical definition");
        let physical = (definition.schema)();
        let registered = iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&physical)
            .expect("the physical schema has an Iceberg projection");
        let stamped =
            stamp_registered_field_ids(&RecordBatch::new_empty(Arc::clone(&physical)), &registered)
                .expect("every physical field is registered")
                .schema();
        for schema in [&physical, &stamped] {
            for field in schema.fields() {
                assert_untagged(field, name);
            }
            CanonicalPhysicalFingerprint::from_physical_fields(schema.fields())
                .expect("an untagged canonical schema fingerprints");
        }

        let ledger = (definition.canonical_fields)().expect("canonical ledger");
        let mut sensitive = ledger
            .iter()
            .filter(|field| field.class.is_sensitive())
            .map(|field| field.name)
            .collect::<Vec<_>>();
        let mut declared = definition.sensitive_payload_columns.to_vec();
        sensitive.sort_unstable();
        declared.sort_unstable();
        assert_eq!(declared, sensitive, "{name} sensitive payload columns");
    }
}

/// The canonical fingerprint encoding is byte-stable and ignores field ids.
///
/// The fixture carries `PARQUET:field_id` entries, as a schema stamped
/// from a registered table does, to pin that the ids contribute nothing,
/// and semantic metadata entries, to pin their sorted encoding.
///
/// # Panics
///
/// Panics when the pre-hash encoding or its digest differs from the pinned
/// golden, which would silently change every canonical table's identity,
/// or when stripping the ids changes the encoding.
#[test]
fn canonical_physical_fingerprint_bytes_are_stable() {
    let field_id = |id: &str| HashMap::from([(fields::PARQUET_FIELD_ID.to_owned(), id.to_owned())]);
    let child = Field::new("item", DataType::Utf8, true).with_metadata(field_id("3"));
    let naive = Field::new(
        "naive",
        DataType::Timestamp(ArrowTimeUnit::Microsecond, None),
        false,
    )
    .with_metadata(field_id("2"));
    let zoned = Field::new(
        "zoned",
        DataType::Timestamp(ArrowTimeUnit::Microsecond, Some("".into())),
        true,
    )
    .with_metadata(HashMap::from([
        ("b".to_owned(), "2".to_owned()),
        (fields::PARQUET_FIELD_ID.to_owned(), "4".to_owned()),
        ("a".to_owned(), "1".to_owned()),
    ]));
    let nested = Field::new(
        "nested",
        DataType::Struct(Fields::from(vec![
            Field::new("values", DataType::List(Arc::new(child)), false)
                .with_metadata(field_id("5")),
        ])),
        true,
    )
    .with_metadata(field_id("1"));

    let schema = Fields::from(vec![nested, naive, zoned]);
    let bytes = canonical_physical_fingerprint_bytes(&schema).expect("the schema encodes");
    assert_eq!(
        canonical_physical_fingerprint_bytes(
            &schema.iter().map(|field| without_field_id(field)).collect()
        )
        .expect("the id-free schema encodes"),
        bytes,
        "field ids contribute nothing to the encoding"
    );
    let hex = bytes.iter().fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    assert_eq!(
        hex,
        "0300000003000000066e65737465640c0100000000000000010000000676616c7565730b000000000000000001000000046974656d07010000000000000000000000056e616976650a0200000000000000000000000000057a6f6e65640a0201000000000100000002000000016100000001310000000162000000013200000000"
    );
    assert_eq!(
        CanonicalPhysicalFingerprint::from_physical_fields(&schema)
            .expect("the schema fingerprints")
            .to_hex(),
        "f7a36a07c324e57f61d58c8a274a24cdc1066684d925807c2aa425471c5cfbeb"
    );
}

/// Stamping adopts the registered table's ids without changing identity.
///
/// The registry is Iceberg's own automatic assignment over each canonical
/// physical schema, as table creation produces it.
///
/// # Panics
///
/// Panics when a stamped schema does not convert back to exactly the
/// registered Iceberg struct, when stamping changes the canonical physical
/// fingerprint, or when a field the table lacks is stamped.
#[test]
fn stamped_batches_carry_the_registered_field_ids() {
    for (namespace, name) in [
        ("traces", "spans"),
        ("logs", "records"),
        ("metrics", "points"),
    ] {
        let definition = builtin_table(namespace, name).expect("canonical definition");
        let physical = (definition.schema)();
        let registered = iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&physical)
            .expect("the physical schema has an Iceberg projection");
        let stamped =
            stamp_registered_field_ids(&RecordBatch::new_empty(Arc::clone(&physical)), &registered)
                .expect("every physical field is registered");
        let adopted = iceberg::arrow::arrow_schema_to_schema(&stamped.schema())
            .expect("every stamped field carries an id");
        assert_eq!(
            adopted.as_struct(),
            registered.as_struct(),
            "{name} adopts the table ids"
        );
        assert_eq!(
            CanonicalPhysicalFingerprint::from_physical_fields(stamped.schema().fields())
                .expect("the stamped schema fingerprints"),
            (definition.canonical_physical_fingerprint)().expect("canonical fingerprint"),
            "{name} keeps its canonical identity"
        );

        let mut extra: Vec<Field> = physical
            .fields()
            .iter()
            .map(|field| field.as_ref().clone())
            .collect();
        extra.push(Field::new("unregistered", DataType::Utf8, true));
        assert!(
            stamp_registered_field_ids(
                &RecordBatch::new_empty(Arc::new(Schema::new(extra))),
                &registered
            )
            .is_err(),
            "{name} refuses a field its table does not register"
        );
    }
}

/// Stamping a populated Map column re-types its entries in place.
///
/// The key and value take their registered ids and the stamped column
/// keeps every entry, null map, and null value it arrived with.
///
/// # Panics
///
/// Panics when stamping refuses the Map, a key or value lacks its
/// registered id, or a value changes.
#[test]
fn stamped_map_columns_carry_registered_entry_ids() {
    use arrow::array::{Array, ArrayRef, AsArray, Int64Array, MapArray, StringArray, StructArray};
    use arrow::buffer::{NullBuffer, OffsetBuffer};

    let entries = StructArray::new(
        Fields::from(vec![
            Field::new("key", DataType::Utf8, false),
            Field::new("value", DataType::Int64, true),
        ]),
        vec![
            Arc::new(StringArray::from(vec!["a", "b", "c"])) as ArrayRef,
            Arc::new(Int64Array::from(vec![Some(1), None, Some(3)])),
        ],
        None,
    );
    let map = MapArray::new(
        Arc::new(Field::new("key_value", entries.data_type().clone(), false)),
        OffsetBuffer::from_lengths([2, 0, 1]),
        entries,
        Some(NullBuffer::from(vec![true, false, true])),
        false,
    );
    let schema = Arc::new(Schema::new(vec![Field::new(
        "attrs",
        map.data_type().clone(),
        true,
    )]));
    let registered = iceberg::arrow::arrow_schema_to_schema_auto_assign_ids(&schema)
        .expect("the map has an Iceberg projection");
    let batch =
        RecordBatch::try_new(schema, vec![Arc::new(map) as ArrayRef]).expect("valid map batch");

    let stamped = stamp_registered_field_ids(&batch, &registered).expect("the map is registered");

    let adopted = iceberg::arrow::arrow_schema_to_schema(&stamped.schema())
        .expect("every stamped field carries an id");
    assert_eq!(adopted.as_struct(), registered.as_struct());
    let (before, after) = (batch.column(0).as_map(), stamped.column(0).as_map());
    assert_eq!(after.offsets(), before.offsets());
    assert_eq!(after.nulls(), before.nulls());
    assert_eq!(after.keys(), before.keys());
    assert_eq!(after.values(), before.values());
}

/// Every built-in declares exactly the Arrow form Iceberg stores for it.
///
/// Iceberg is the one schema authority, so a built-in's physical schema
/// must already be a fixed point of [`iceberg_form`]: no timezone,
/// element-name, or width spelling may differ from what the registered
/// table reads back. The comparison is the exact-layout fingerprint, which
/// commits names, order, nullability, and exact types at every depth and
/// ignores metadata.
///
/// # Panics
///
/// Panics when a built-in column has no Iceberg type or its declaration
/// differs from its Iceberg form.
#[test]
fn every_builtin_declares_its_iceberg_form() {
    let exact = |field: &Field| {
        crate::schema::SchemaFingerprint::from_arrow_schema_exact(&Schema::new(vec![field.clone()]))
    };
    let mut differing = Vec::new();
    for definition in builtin_tables().iter().chain(&PROSPECTIVE_TABLES) {
        for declared in (definition.schema)().fields() {
            let stored = iceberg_form(declared).expect("every built-in column has an Iceberg type");
            if exact(declared) != exact(&stored) {
                differing.push(format!(
                    "{}.{}.{}: declared {} but Iceberg stores {}",
                    definition.namespace,
                    definition.name,
                    declared.name(),
                    declared.data_type(),
                    stored.data_type(),
                ));
            }
        }
    }
    assert!(differing.is_empty(), "{}", differing.join("\n"));
}

/// Every spelling of one Iceberg type, a timestamp in any zone included,
/// registers as Iceberg's single Arrow form, and a type with no Iceberg
/// column is refused.
///
/// The stored form carries no field id at any depth, keeps a Variant's
/// extension type, and is its own form, so registering a stored or described
/// schema again cannot change it. Each refused type is refused nested in a
/// struct and as a map value as well as top level.
///
/// # Panics
///
/// Panics when a spelling stores as another type, an id survives, the form
/// is not a fixed point, or an unstorable type is accepted.
#[test]
fn declared_columns_register_as_their_one_iceberg_form() {
    let map = |key_nullable: bool, value: DataType| {
        DataType::Map(
            Arc::new(Field::new(
                "entries",
                DataType::Struct(Fields::from(vec![
                    Field::new("k", DataType::Utf8, key_nullable),
                    Field::new("v", value, true),
                ])),
                false,
            )),
            false,
        )
    };
    let element = |data_type: DataType| Arc::new(Field::new("element", data_type, true));
    for (declared, stored) in [
        (DataType::Int8, DataType::Int32),
        (DataType::UInt16, DataType::Int32),
        (DataType::UInt32, DataType::Int64),
        (
            DataType::Timestamp(ArrowTimeUnit::Microsecond, Some("UTC".into())),
            DataType::Timestamp(ArrowTimeUnit::Microsecond, Some("+00:00".into())),
        ),
        (
            DataType::Timestamp(ArrowTimeUnit::Microsecond, Some("America/New_York".into())),
            DataType::Timestamp(ArrowTimeUnit::Microsecond, Some("+00:00".into())),
        ),
        (DataType::LargeUtf8, DataType::Utf8),
        (DataType::Binary, DataType::LargeBinary),
        (
            DataType::List(Arc::new(Field::new("item", DataType::Int16, true))),
            DataType::List(element(DataType::Int32)),
        ),
        (
            map(true, DataType::Int8),
            DataType::Map(
                Arc::new(Field::new(
                    "key_value",
                    DataType::Struct(Fields::from(vec![
                        Field::new("key", DataType::Utf8, false),
                        Field::new("value", DataType::Int32, true),
                    ])),
                    false,
                )),
                false,
            ),
        ),
    ] {
        let form = iceberg_form(&Field::new("c", declared.clone(), true))
            .unwrap_or_else(|error| panic!("{declared} is storable: {error}"));
        assert_eq!(form, Field::new("c", stored, true), "{declared}");
        assert_eq!(iceberg_form(&form).expect("the form is storable"), form);
    }
    let variant = variant_field("payload", true);
    let form = iceberg_form(&variant).expect("a Variant is storable");
    assert!(is_variant(&form), "the Variant keeps its extension type");
    assert_eq!(iceberg_form(&form).expect("the form is storable"), form);

    for unstorable in [
        DataType::UInt64,
        DataType::Date64,
        DataType::Time32(ArrowTimeUnit::Second),
        DataType::Time64(ArrowTimeUnit::Nanosecond),
        DataType::Timestamp(ArrowTimeUnit::Second, None),
        DataType::Timestamp(ArrowTimeUnit::Millisecond, Some("UTC".into())),
    ] {
        for declared in [
            unstorable.clone(),
            DataType::Struct(Fields::from(vec![Field::new(
                "inner",
                unstorable.clone(),
                true,
            )])),
            map(false, unstorable.clone()),
        ] {
            assert!(
                iceberg_form(&Field::new("c", declared.clone(), true)).is_err(),
                "{declared} must be refused"
            );
        }
    }
}

/// The registry dispatches one canonical value validator per signal table,
/// and each signal definition refuses invalid Variant bytes with the
/// catalogued error through the shared Variant pass.
///
/// # Panics
///
/// Panics when a canonical built-in carries no validator, when invalid
/// Variant bytes or a foreign metric kind column are admitted, or when a
/// pre-declared built-in claims a canonical validator it cannot own.
#[test]
fn builtin_registry_dispatches_canonical_value_validation() {
    let (spans, _) =
        crate::tables::traces::project_resource_spans(&span_fixture(), None, usize::MAX)
            .expect("the span fixture projects");
    let (logs, _) = crate::tables::logs::project_resource_logs(&log_fixture(), None, usize::MAX)
        .expect("the log fixture projects");
    let (points, _) =
        crate::tables::metrics::project_resource_metrics(&metric_fixture(), None, usize::MAX)
            .expect("the metric fixture projects");

    for (namespace, name, projected) in [
        ("traces", "spans", spans),
        ("logs", "records", logs),
        ("metrics", "points", points),
    ] {
        let definition = builtin_table(namespace, name).expect("canonical built-in");
        let validate = definition.canonical_validator;
        let batch = crate::tables::signal::without_correlation_columns(&projected)
            .expect("the correlation columns split off cleanly");
        validate(&batch).expect("the table's own projection validates");

        let corrupted = RecordBatch::try_new(
            batch.schema(),
            batch
                .schema()
                .fields()
                .iter()
                .zip(batch.columns())
                .map(|(field, column)| {
                    if field.name() == "attributes" {
                        let invalid = || {
                            Arc::new(BinaryArray::from_iter_values(std::iter::repeat_n(
                                [0xff_u8].as_slice(),
                                batch.num_rows(),
                            ))) as Arc<dyn Array>
                        };
                        let DataType::Struct(children) =
                            wyrd_types::variant::variant_storage_type()
                        else {
                            panic!("Variant storage is a struct");
                        };
                        Arc::new(StructArray::new(children, vec![invalid(), invalid()], None))
                            as Arc<dyn Array>
                    } else {
                        Arc::clone(column)
                    }
                })
                .collect(),
        )
        .expect("the corrupted batch still assembles");
        let refusal = validate(&corrupted).expect_err("invalid Variant bytes are refused");
        assert_eq!(
            refusal.code(),
            "WYRD_VALA_400_VARIANT_INVALID_JSON",
            "{namespace}.{name} refuses invalid Variant bytes with the catalogued code"
        );
    }

    // A summary point may not populate a numeric kind's column, which the
    // ledger schema alone cannot express.
    let (points, _) =
        crate::tables::metrics::project_resource_metrics(&metric_fixture(), None, usize::MAX)
            .expect("the metric fixture projects");
    let points = crate::tables::signal::without_correlation_columns(&points)
        .expect("the correlation columns split off cleanly");
    let kind_violation = RecordBatch::try_new(
        points.schema(),
        points
            .schema()
            .fields()
            .iter()
            .zip(points.columns())
            .map(|(field, column)| {
                if field.name() == "int_value" {
                    Arc::new(Int64Array::from(vec![Some(1_i64); points.num_rows()]))
                        as Arc<dyn Array>
                } else {
                    Arc::clone(column)
                }
            })
            .collect(),
    )
    .expect("the kind-violating batch still assembles");
    let validate = builtin_table("metrics", "points")
        .expect("points definition")
        .canonical_validator;
    assert!(
        validate(&kind_violation).is_err(),
        "a point may not populate a foreign kind's column"
    );

    let drift = builtin_table("drift", "observations").expect("drift observations definition");
    let empty = RecordBatch::new_empty(Arc::new(Schema::new((drift.arrow_fields)())));
    assert_eq!(
        (drift.canonical_validator)(&empty).expect("a declared batch validates"),
        empty,
        "a pre-declared built-in's validator returns its batch unchanged"
    );
}

/// Assert every widened or re-spelled physical type drifts the identity.
///
/// `Utf8`/`LargeUtf8`, `Binary`/`LargeBinary`, and Iceberg's `+00:00` zone
/// re-spelled as Arrow's `UTC` are the normalizations an Arrow-normalizing
/// intermediary would silently apply, so each one is walked over the real
/// physical schema.
///
/// # Panics
///
/// Panics when a widened field leaves the fingerprint unchanged, or when
/// the schema exercises fewer than three drift dimensions.
fn assert_widening_and_timezone_drift(physical: &Schema, baseline: CanonicalPhysicalFingerprint) {
    let widen = |data_type: &DataType| match data_type {
        DataType::Utf8 => Some(DataType::LargeUtf8),
        DataType::Binary => Some(DataType::LargeBinary),
        DataType::Timestamp(unit, Some(_)) => Some(DataType::Timestamp(*unit, Some("UTC".into()))),
        _ => None,
    };
    let mut widened = 0_usize;
    for (index, field) in physical.fields().iter().enumerate() {
        let Some(data_type) = widen(field.data_type()) else {
            continue;
        };
        widened += 1;
        let mut fields: Vec<Arc<Field>> = physical.fields().iter().map(Arc::clone).collect();
        fields[index] = Arc::new(
            Field::new(field.name(), data_type, field.is_nullable())
                .with_metadata(field.metadata().clone()),
        );
        // A widened type may be refused outright rather than fingerprinted;
        // either way it never resolves back to the baseline identity.
        assert!(
            !CanonicalPhysicalFingerprint::from_physical_fields(&Fields::from(fields))
                .is_ok_and(|drifted| drifted == baseline),
            "a widened or re-spelled {} drifts the canonical physical identity",
            field.name()
        );
    }
    assert!(
        widened >= 3,
        "the physical schema must exercise string, binary, and timestamp drift"
    );
}

/// The canonical physical identity rejects every normalized drift dimension.
///
/// # Panics
///
/// Panics when a widened type, a changed timezone spelling, a gained nested
/// metadata entry, an unknown `wyrd_*` field, or a duplicated reserved
/// field leaves the canonical physical fingerprint unchanged, or when a
/// registered field id changes it.
#[test]
fn resolved_identity_rejects_normalized_physical_drift() {
    let definition = builtin_table("traces", "spans").expect("spans definition");
    let identity = ResolvedSchemaIdentity::for_builtin(definition);
    let baseline = identity
        .canonical_physical_fingerprint
        .expect("a canonical built-in resolves a physical fingerprint");
    let physical = (definition.schema)();

    assert_widening_and_timezone_drift(&physical, baseline);

    let mutate_first = |predicate: fn(&Field) -> bool, mutate: &dyn Fn(&Field) -> Field| {
        let mut fields: Vec<Arc<Field>> = physical.fields().iter().map(Arc::clone).collect();
        let index = fields
            .iter()
            .position(|field| predicate(field))
            .expect("the physical schema carries the drift target");
        fields[index] = Arc::new(mutate(&fields[index]));
        Fields::from(fields)
    };

    let nested_metadata_gained = mutate_first(
        |field| matches!(field.data_type(), DataType::List(_)),
        &|field| match field.data_type() {
            DataType::List(element) => Field::new(
                field.name(),
                DataType::List(Arc::new(element.as_ref().clone().with_metadata(
                    std::collections::HashMap::from([(
                        "fixture:note".to_owned(),
                        "drift".to_owned(),
                    )]),
                ))),
                field.is_nullable(),
            )
            .with_metadata(field.metadata().clone()),
            other => Field::new(field.name(), other.clone(), field.is_nullable()),
        },
    );
    assert!(
        !CanonicalPhysicalFingerprint::from_physical_fields(&nested_metadata_gained)
            .is_ok_and(|drifted| drifted == baseline),
        "a nested child that gains semantic metadata drifts the canonical physical identity"
    );

    let field_id_stamped = mutate_first(|_| true, &|field| {
        let mut metadata = field.metadata().clone();
        metadata.insert(fields::PARQUET_FIELD_ID.to_owned(), "9999".to_owned());
        Field::new(field.name(), field.data_type().clone(), field.is_nullable())
            .with_metadata(metadata)
    });
    assert_eq!(
        CanonicalPhysicalFingerprint::from_physical_fields(&field_id_stamped)
            .expect("a stamped field still fingerprints"),
        baseline,
        "a registered field id is not part of the canonical physical identity"
    );

    let mut unknown: Vec<Arc<Field>> = physical.fields().iter().map(Arc::clone).collect();
    unknown.push(Arc::new(Field::new("wyrd_unknown", DataType::Utf8, true)));
    assert_ne!(
        CanonicalPhysicalFingerprint::from_physical_fields(&Fields::from(unknown))
            .expect("an extra field still fingerprints"),
        baseline,
        "an unknown wyrd_* field drifts the canonical physical identity"
    );

    let mut duplicated: Vec<Arc<Field>> = physical.fields().iter().map(Arc::clone).collect();
    let reserved = physical
        .fields()
        .iter()
        .find(|field| field.name() == WYRD_INGESTED_AT)
        .expect("the physical schema carries the reserved envelope")
        .clone();
    duplicated.push(reserved);
    assert_ne!(
        CanonicalPhysicalFingerprint::from_physical_fields(&Fields::from(duplicated))
            .expect("a duplicated field still fingerprints"),
        baseline,
        "a duplicated reserved field drifts the canonical physical identity"
    );
}

/// A nullable Struct is admitted only wholly present or wholly absent.
///
/// The helper is driven through all four parent/child validity states,
/// then the Calls validator is shown to refuse a partial
/// value in its declared Struct column.
///
/// # Panics
///
/// Panics when a complete or absent value is refused, or a partial value
/// reaches a table's durable path.
#[test]
fn partial_nullable_structs_are_refused() {
    let children = Fields::from(vec![utf8("deployment", true), utf8("model", true)]);
    let model = |parent: Vec<bool>, child: Vec<Option<&str>>| {
        let child = Arc::new(StringArray::from(child)) as ArrayRef;
        let column = StructArray::new(
            children.clone(),
            vec![Arc::clone(&child), child],
            Some(NullBuffer::from(parent)),
        );
        RecordBatch::try_from_iter([("m", Arc::new(column) as ArrayRef)]).expect("batch")
    };
    refuse_partial_structs(&model(vec![true, false], vec![Some("a"), None]), &["m"])
        .expect("complete-present and null-absent rows are admitted");
    for (parent, child) in [(true, None), (false, Some("a"))] {
        let refusal = refuse_partial_structs(&model(vec![parent], vec![child]), &["m"])
            .expect_err("a partial value is refused");
        assert_eq!(
            refusal.code(),
            "WYRD_VALA_400_SCHEMA_PARSE",
            "{parent} {child:?}"
        );
    }

    // One declared row: nullable columns null, required ones filled.
    let filled = |data_type: &DataType| {
        let data = new_null_array(data_type, 1).to_data();
        make_array(data.into_builder().nulls(None).build().expect("unmasked"))
    };
    let refuses_partial = |namespace: &str, name: &str, column: &str, partial: ArrayRef| {
        let definition = builtin_table(namespace, name).expect("built-in");
        let fields = (definition.arrow_fields)();
        let columns = fields
            .iter()
            .map(|field| match field.name() == column {
                true => Arc::clone(&partial),
                false if field.is_nullable() => new_null_array(field.data_type(), 1),
                false => match field.data_type() {
                    DataType::Struct(nested) => Arc::new(StructArray::new(
                        nested.clone(),
                        nested.iter().map(|f| filled(f.data_type())).collect(),
                        None,
                    )) as ArrayRef,
                    data_type => filled(data_type),
                },
            })
            .collect();
        let batch =
            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("declared row");
        let refusal = (definition.canonical_validator)(&batch)
            .expect_err("a partial Struct is refused before durable work");
        assert_eq!(
            refusal.code(),
            "WYRD_VALA_400_SCHEMA_PARSE",
            "{namespace}.{name}"
        );
    };
    refuses_partial(
        "gateway",
        "calls",
        gateway::RESOLVED_MODEL,
        Arc::new(model(vec![true], vec![None]).column(0).as_struct().clone()),
    );
}

/// The metric points validator refuses a partly present bucket set.
///
/// A projected point with no buckets gets its `offset` child set while the
/// collection stays null; the validator must refuse it before durable work.
///
/// # Panics
///
/// Panics when the fixture stops projecting, its first point gains buckets,
/// or the partial bucket set is admitted.
#[test]
fn partial_metric_buckets_are_refused() {
    let filled = |data_type: &DataType| {
        let data = new_null_array(data_type, 1).to_data();
        make_array(data.into_builder().nulls(None).build().expect("unmasked"))
    };
    let (points, _) =
        crate::tables::metrics::project_resource_metrics(&metric_fixture(), None, usize::MAX)
            .expect("the metric fixture projects");
    let points = crate::tables::signal::without_correlation_columns(&points)
        .expect("the correlation columns split off cleanly");
    let buckets = points
        .column_by_name("positive_buckets")
        .expect("bucket column")
        .as_struct();
    assert!(
        buckets.is_null(0),
        "the fixture's first point has no buckets"
    );
    let (bucket_fields, mut bucket_children, nulls) = buckets.clone().into_parts();
    bucket_children[0] = filled(bucket_fields[0].data_type());
    let bucket_children = bucket_children
        .into_iter()
        .map(|child| make_array(child.to_data().slice(0, 1)))
        .collect();
    let partial: ArrayRef = Arc::new(StructArray::new(
        bucket_fields,
        bucket_children,
        nulls.map(|nulls| nulls.slice(0, 1)),
    ));
    let points = points.slice(0, 1);
    let mut columns = points.columns().to_vec();
    let index = points
        .schema()
        .index_of("positive_buckets")
        .expect("bucket index");
    columns[index] = partial;
    let partial_points = RecordBatch::try_new(points.schema(), columns).expect("points");
    let refusal = crate::tables::metrics::validate_metric_points(&partial_points)
        .expect_err("a partial bucket set is refused");
    assert_eq!(refusal.code(), "WYRD_VALA_400_SCHEMA_PARSE");
}

/// Pins the revision-10 Variant contract and every built-in Variant/Struct layout.
///
/// One test owns the persisted shapes a reader depends on: the `0x0d`
/// fingerprint tag with no storage children, the fixed depth and size
/// limits, each catalogued Variant error's code and detail fields, the
/// exact `resource_entity_refs` layouts, and every built-in column
/// revision 10 stores as Variant.
///
/// # Panics
///
/// Panics when any locked value, layout, code, or detail field drifts.
#[test]
fn variant_contract_and_builtin_schemas_are_stable() {
    assert_variant_identity_and_errors();
    assert_builtin_variant_columns();
}

/// Pins the Variant tag, limits, fingerprint bytes, and each catalogued
/// Variant error's code and detail fields.
///
/// # Panics
///
/// Panics when any of those locked values drifts.
fn assert_variant_identity_and_errors() {
    assert_eq!(VARIANT_TYPE_TAG, 0x0d);
    assert_eq!(VARIANT_MAX_DEPTH, 64);
    assert_eq!(VARIANT_MAX_ENCODED_BYTES, 8_388_608);

    // A Variant commits its name, tag, and zero children; neither the
    // storage children nor the extension keys enter the identity.
    let bytes =
        canonical_physical_fingerprint_bytes(&Fields::from(vec![variant_field("payload", true)]))
            .expect("a Variant schema encodes");
    let hex = bytes.iter().fold(String::new(), |mut hex, byte| {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    assert_eq!(hex, "0300000001000000077061796c6f61640d010000000000000000");

    for (violation, code, detail_keys) in [
        (
            VariantViolation::InvalidJson { path: "/a".into() },
            "WYRD_VALA_400_VARIANT_INVALID_JSON",
            &["field", "path", "row"][..],
        ),
        (
            VariantViolation::NumericOutOfRange {
                path: "/n".into(),
                numeric_kind: "integer",
            },
            "WYRD_VALA_400_VARIANT_NUMERIC_OUT_OF_RANGE",
            &["field", "numeric_kind", "path", "row"][..],
        ),
        (
            VariantViolation::TooDeep {
                path: "/d".into(),
                depth: 65,
            },
            "WYRD_VALA_400_VARIANT_TOO_DEEP",
            &["depth", "field", "limit", "path", "row"][..],
        ),
        (
            VariantViolation::TooLarge { bytes: 9_000_000 },
            "WYRD_VALA_413_VARIANT_TOO_LARGE",
            &["bytes", "field", "limit", "row"][..],
        ),
    ] {
        let error = violation.into_error("payload", 3);
        assert_eq!(error.code(), code);
        let wire = serde_json::to_value(&error).expect("the error serializes");
        let mut keys: Vec<&str> = wire["data"]
            .as_object()
            .expect("the error carries detail fields")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, detail_keys, "{code} detail fields");
    }
}

/// Pins every built-in column stored as Variant and the locked
/// `resource_entity_refs` Struct list of each signal table.
///
/// # Panics
///
/// Panics when a column is not Variant or an entity-reference shape drifts.
fn assert_builtin_variant_columns() {
    let entity_ref = entity_ref_list_type();
    for (namespace, name, variants) in [
        (
            "traces",
            "spans",
            &["attributes", "resource_attributes", "scope_attributes"][..],
        ),
        (
            "logs",
            "records",
            &[
                "body",
                "attributes",
                "resource_attributes",
                "scope_attributes",
            ][..],
        ),
        (
            "metrics",
            "points",
            &[
                "metadata",
                "attributes",
                "resource_attributes",
                "scope_attributes",
            ][..],
        ),
        ("verification", "execution_outputs", &["output"][..]),
        ("verification", "execution_events", &["value"][..]),
        ("verification", "evidence", &["value"][..]),
        (
            "verification",
            "execution_inputs",
            &["inputs", "activation"][..],
        ),
        (
            "gateway",
            "calls",
            &["request_payload", "response_payload"][..],
        ),
        ("system", "audit_log", &["detail"][..]),
    ] {
        let schema = (builtin_table(namespace, name).expect("built-in").schema)();
        for column in variants {
            let field = schema
                .field_with_name(column)
                .unwrap_or_else(|_| panic!("bifrost.{namespace}.{name}.{column} exists"));
            assert!(
                is_variant(field),
                "bifrost.{namespace}.{name}.{column} is Variant"
            );
        }
        if matches!(namespace, "traces" | "logs" | "metrics") {
            assert_entity_refs(&schema, namespace, name, &entity_ref);
        }
    }
}

/// The locked `resource_entity_refs` Arrow type: a required list of
/// required `type`, `id_keys`, `description_keys`, `schema_url` Structs.
fn entity_ref_list_type() -> DataType {
    DataType::List(Arc::new(Field::new(
        iceberg::spec::LIST_FIELD_NAME,
        DataType::Struct(Fields::from(vec![
            Field::new("type", DataType::Utf8, false),
            Field::new(
                "id_keys",
                DataType::List(Arc::new(Field::new(
                    iceberg::spec::LIST_FIELD_NAME,
                    DataType::Utf8,
                    false,
                ))),
                false,
            ),
            Field::new(
                "description_keys",
                DataType::List(Arc::new(Field::new(
                    iceberg::spec::LIST_FIELD_NAME,
                    DataType::Utf8,
                    false,
                ))),
                false,
            ),
            Field::new("schema_url", DataType::Utf8, false),
        ])),
        false,
    )))
}

/// Asserts the signal table `namespace`.`name` carries a required
/// `resource_entity_refs` column shaped exactly as `entity_ref`, with its
/// Struct children in locked order.
///
/// # Panics
///
/// Panics when the column is missing, nullable, or its shape or field
/// order drifts.
fn assert_entity_refs(schema: &Schema, namespace: &str, name: &str, entity_ref: &DataType) {
    let refs = schema
        .field_with_name("resource_entity_refs")
        .expect("signal tables carry entity references");
    assert!(!refs.is_nullable());
    assert_same_layout(
        &Fields::from(vec![Field::new(
            "resource_entity_refs",
            entity_ref.clone(),
            false,
        )]),
        &Fields::from(vec![refs.clone()]),
        &format!("bifrost.{namespace}.{name}.resource_entity_refs"),
    );
    let DataType::List(element) = refs.data_type() else {
        panic!("resource_entity_refs is a list");
    };
    let DataType::Struct(children) = element.data_type() else {
        panic!("each entity reference is a Struct");
    };
    let order: Vec<&str> = children.iter().map(|child| child.name().as_str()).collect();
    assert_eq!(
        order,
        ["type", "id_keys", "description_keys", "schema_url"],
        "entity reference field order"
    );
}
