//! `bifrost.experiments.*` — Experiment tracking history.
//!
//! Five append-only tables hold what Runs record: lifecycle and metadata
//! revisions, immutable parameters, user metric observations, hardware
//! measurements, and Card associations. This module owns their authored schemas and physical
//! layouts only; the server stages every row through Scribe under a durable
//! batch fence and reads them back through Oracle. Every row names its exact
//! Experiment in `experiment_card_uid` and its Run in the managed `run_id`;
//! every child row also carries its Run's `run_started_at`, so a Run-start
//! cohort predicate applies to children without a join.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Fields};
use wyrd_spec::vala::api::PhysicalLayoutWire;
use wyrd_spec::vala::managed_columns::RUN_ID;
use wyrd_types::variant::variant_field;

use crate::tables::fields::{boolean, float64, int64, ts_us_utc, utf8};
use crate::tables::{DomainTable, daily_layout, sort_asc, sort_desc, with_shared_dimensions};

/// Column naming the exact Experiment version a row belongs to.
pub const EXPERIMENT_CARD_UID: &str = "experiment_card_uid";
/// Column holding the accepted Run operation a row was recorded by.
pub const RUN_SEQUENCE: &str = "run_sequence";
/// Column holding a row's stable position within its operation.
pub const RECORD_ORDINAL: &str = "record_ordinal";
/// Column on every child row holding its Run's server start instant.
pub const RUN_STARTED_AT: &str = "run_started_at";

/// Columns every child table declares first: the exact Experiment, the
/// Run's start instant, and the accepted operation that recorded the row.
fn child_fields(own: Vec<Field>) -> Vec<Field> {
    let mut fields = vec![
        utf8(EXPERIMENT_CARD_UID, false),
        ts_us_utc(RUN_STARTED_AT, false),
        int64(RUN_SEQUENCE, false),
    ];
    fields.extend(own);
    with_shared_dimensions(fields)
}

/// `bifrost.experiments.runs` — one row per accepted lifecycle or metadata
/// revision of a Run.
///
/// Each revision carries the Run's whole current state, so the row with the
/// highest `run_sequence` is the Run as recorded. `experiment_name` and
/// `experiment_version` are the readable identity of `experiment_card_uid`
/// and the `source_repository_*` columns that of the producing Repository
/// Card. `status` is `running`, `finished`, `failed`, or `killed`;
/// `started_at` and `ended_at` are server instants. `closed_sequence` is
/// set on the terminal revision and names the last operation the Run
/// accepted. The terminal revision also carries what that history holds:
/// `expected_parameter_count` distinct parameter names and
/// `expected_metric_rows`, `expected_hardware_rows` and
/// `expected_association_rows` child rows, each null while the Run runs and
/// nonnegative, zero included, once it ended. `table_outputs` lists the
/// native table outputs the Run has bound, with each one's accepted row
/// total in `expected_rows` once it ended. A reader holds the complete
/// history only when the rows visible through `closed_sequence` match every
/// total. `labels` is the current label map. `hardware_enabled` and
/// `hardware_limitations` record the producer's sampler state.
pub struct RunsTable;

impl RunsTable {
    /// Arrow type of the `hardware_limitations` column: one element per
    /// measurement the producer reported unavailable.
    #[must_use]
    pub fn hardware_limitations_type() -> DataType {
        DataType::List(Arc::new(Field::new(
            iceberg::spec::LIST_FIELD_NAME,
            DataType::Struct(Fields::from(vec![
                utf8("producer_id", true),
                utf8("measurement", false),
                utf8("reason", false),
                ts_us_utc("observed_at", false),
            ])),
            false,
        )))
    }

    /// Arrow type of the `table_outputs` column: one element per native table
    /// output the Run has bound.
    #[must_use]
    pub fn table_outputs_type() -> DataType {
        DataType::List(Arc::new(Field::new(
            iceberg::spec::LIST_FIELD_NAME,
            DataType::Struct(Fields::from(vec![
                utf8("name", false),
                utf8("table_uid", false),
                utf8("table_name", false),
                int64("expected_rows", true),
            ])),
            false,
        )))
    }
}

impl DomainTable for RunsTable {
    /// Lives in `bifrost.experiments`.
    const NAMESPACE: &'static str = "experiments";
    /// Table segment of the fixed `bifrost.experiments.runs` FQN.
    const NAME: &'static str = "runs";
    /// A revision exists only once its batch fence commits.
    const FENCED_ONLY: bool = true;

    /// Authored columns in order; managed columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            utf8(EXPERIMENT_CARD_UID, false),
            utf8("experiment_name", false),
            utf8("experiment_version", false),
            int64(RUN_SEQUENCE, false),
            utf8("run_name", true),
            utf8("parent_run_id", true),
            utf8("status", false),
            ts_us_utc("started_at", false),
            ts_us_utc("ended_at", true),
            utf8("description", true),
            variant_field("labels", false),
            utf8("source_repository_uid", true),
            utf8("source_repository_name", true),
            utf8("source_repository_version", true),
            utf8("source_commit", true),
            utf8("source_uri", true),
            boolean("source_dirty", true),
            boolean("hardware_enabled", false),
            Field::new(
                "hardware_limitations",
                Self::hardware_limitations_type(),
                false,
            ),
            int64("closed_sequence", true),
            int64("expected_parameter_count", true),
            int64("expected_metric_rows", true),
            int64("expected_hardware_rows", true),
            int64("expected_association_rows", true),
            Field::new("table_outputs", Self::table_outputs_type(), false),
        ])
    }

    /// Daily partitions on `started_at`, sorted by Experiment, newest start,
    /// Run and newest revision, so one Experiment's Runs and one Run's
    /// revisions are adjacent; Blooms on the Experiment, Run, parent and
    /// source identities a search selects by equality.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            "started_at",
            vec![
                sort_asc(EXPERIMENT_CARD_UID),
                sort_desc("started_at"),
                sort_asc(RUN_ID),
                sort_desc(RUN_SEQUENCE),
            ],
            &[
                EXPERIMENT_CARD_UID,
                "experiment_name",
                RUN_ID,
                "parent_run_id",
                "source_repository_uid",
            ],
        )
    }
}

/// `bifrost.experiments.parameters` — one row per parameter a Run fixed.
///
/// Logical identity is the Run and `name`. `value_type` is the parameter's
/// wire discriminator (`int`, `float`, `str`, `bool` or `json`) and
/// exactly its slot is set: integers keep their full Int64 range, and a JSON
/// value, JSON null included, is held structured in `value_json`. The server
/// refuses a different value for a recorded name before staging, so this
/// table holds accepted facts only.
pub struct ParametersTable;

impl DomainTable for ParametersTable {
    /// Lives in `bifrost.experiments`.
    const NAMESPACE: &'static str = "experiments";
    /// Table segment of the fixed `bifrost.experiments.parameters` FQN.
    const NAME: &'static str = "parameters";
    /// A parameter exists only once its batch fence commits.
    const FENCED_ONLY: bool = true;

    /// Authored columns in order; managed columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        child_fields(vec![
            utf8("name", false),
            utf8("value_type", false),
            int64("value_int", true),
            float64("value_float", true),
            utf8("value_string", true),
            boolean("value_bool", true),
            variant_field("value_json", true),
        ])
    }

    /// Daily partitions on the Run's start, sorted so one Experiment's
    /// setting is adjacent across its Runs; Blooms on the Experiment, Run,
    /// setting name and text value a parameter filter matches.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            RUN_STARTED_AT,
            vec![
                sort_asc(EXPERIMENT_CARD_UID),
                sort_asc("name"),
                sort_asc(RUN_ID),
            ],
            &[EXPERIMENT_CARD_UID, RUN_ID, "name", "value_string"],
        )
    }
}

/// `bifrost.experiments.metrics` — one row per metric observation.
///
/// Retry identity is the Run, `run_sequence`, and `record_ordinal`; repeated
/// observations are distinct rows. A series is the Run and `name`; its
/// latest observation is the greatest `step`, `observed_at`,
/// `run_sequence` and `record_ordinal`. `value` is finite, `step`
/// nonnegative, and `observed_at` the producer's observation instant.
pub struct MetricsTable;

impl DomainTable for MetricsTable {
    /// Lives in `bifrost.experiments`.
    const NAMESPACE: &'static str = "experiments";
    /// Table segment of the fixed `bifrost.experiments.metrics` FQN.
    const NAME: &'static str = "metrics";
    /// An observation exists only once its batch fence commits.
    const FENCED_ONLY: bool = true;

    /// Authored columns in order; managed columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        child_fields(vec![
            int64(RECORD_ORDINAL, false),
            utf8("name", false),
            float64("value", false),
            int64("step", false),
            ts_us_utc("observed_at", false),
        ])
    }

    /// Daily partitions on `observed_at`, sorted so one Experiment's named
    /// series is adjacent across its Runs, newest step first; Blooms on the
    /// Experiment, Run and metric name a history or ranking selects.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            "observed_at",
            vec![
                sort_asc(EXPERIMENT_CARD_UID),
                sort_asc("name"),
                sort_asc(RUN_ID),
                sort_desc("step"),
            ],
            &[EXPERIMENT_CARD_UID, RUN_ID, "name"],
        )
    }
}

/// `bifrost.experiments.hardware` — one row per hardware measurement.
///
/// Retry identity is the Run, `run_sequence`, and `record_ordinal`. A series
/// is the Run, `producer_id`, `name`, `scope` (`host`, `process`, `core` or
/// `interface`), `resource_key` and `unit`, so different producers, cores
/// and interfaces never merge. `sample_interval_ms`, when set, is positive.
/// Hardware never appears in user metric history or ranking.
pub struct HardwareTable;

impl DomainTable for HardwareTable {
    /// Lives in `bifrost.experiments`.
    const NAMESPACE: &'static str = "experiments";
    /// Table segment of the fixed `bifrost.experiments.hardware` FQN.
    const NAME: &'static str = "hardware";
    /// A measurement exists only once its batch fence commits.
    const FENCED_ONLY: bool = true;

    /// Authored columns in order; managed columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        child_fields(vec![
            int64(RECORD_ORDINAL, false),
            utf8("producer_id", false),
            utf8("name", false),
            float64("value", false),
            ts_us_utc("observed_at", false),
            utf8("unit", false),
            utf8("scope", false),
            utf8("resource_key", true),
            int64("sample_interval_ms", true),
        ])
    }

    /// Daily partitions on `observed_at`, sorted so one Run's producer
    /// series is adjacent in observation order; Blooms on the Experiment,
    /// Run and series identities a chart selects.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            "observed_at",
            vec![
                sort_asc(EXPERIMENT_CARD_UID),
                sort_asc(RUN_ID),
                sort_asc("producer_id"),
                sort_asc("observed_at"),
            ],
            &[
                EXPERIMENT_CARD_UID,
                RUN_ID,
                "name",
                "producer_id",
                "resource_key",
            ],
        )
    }
}

/// `bifrost.experiments.associations` — one row per Card a Run consumed or
/// produced.
///
/// `card_uid` is the exact associated version and `card_kind`, `card_name`
/// and `card_version` its readable identity;
/// `role` is `input` or `output`, `context` the user's purpose, and
/// `logical_path` the Run-relative path of a named Artifact output. Reusing a
/// path keeps the earlier rows: the row with the highest `run_sequence` and
/// `record_ordinal` is the path's current selection.
pub struct AssociationsTable;

impl DomainTable for AssociationsTable {
    /// Lives in `bifrost.experiments`.
    const NAMESPACE: &'static str = "experiments";
    /// Table segment of the fixed `bifrost.experiments.associations` FQN.
    const NAME: &'static str = "associations";
    /// An association exists only once its batch fence commits.
    const FENCED_ONLY: bool = true;

    /// Authored columns in order; managed columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        child_fields(vec![
            int64(RECORD_ORDINAL, false),
            utf8("card_uid", false),
            utf8("card_kind", false),
            utf8("card_name", false),
            utf8("card_version", false),
            utf8("role", false),
            utf8("context", true),
            utf8("logical_path", true),
        ])
    }

    /// Daily partitions on the Run's start, sorted so one Run's output paths
    /// are adjacent, newest revision first; Blooms on the Experiment, Run and
    /// associated Card identities a search filters by.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            RUN_STARTED_AT,
            vec![
                sort_asc(EXPERIMENT_CARD_UID),
                sort_asc(RUN_ID),
                sort_asc("logical_path"),
                sort_desc(RUN_SEQUENCE),
            ],
            &[
                EXPERIMENT_CARD_UID,
                RUN_ID,
                "card_uid",
                "card_name",
                "logical_path",
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
    use wyrd_types::variant::is_variant;

    use wyrd_spec::vala::api::NullOrderWire;

    use super::{AssociationsTable, HardwareTable, MetricsTable, ParametersTable, RunsTable};
    use crate::tables::{DomainTable, SHARED_DIMENSIONS, builtin_table};

    /// Spell one column as `name: type` with `?` when nullable.
    fn spelled(schema: &SchemaRef, name: &str) -> String {
        let field = schema
            .field_with_name(name)
            .expect("the column is declared");
        let ty = match field.data_type() {
            DataType::Utf8 => "Utf8",
            DataType::Int64 => "Int64",
            DataType::Float64 => "Float64",
            DataType::Boolean => "Boolean",
            DataType::Timestamp(TimeUnit::Microsecond, Some(zone)) if &**zone == "+00:00" => {
                "Timestamp"
            }
            DataType::List(_) => "List",
            _ if is_variant(field) => "Variant",
            other => panic!("{name} has unapproved type {other}"),
        };
        format!("{name}: {ty}{}", if field.is_nullable() { "?" } else { "" })
    }

    /// Assert `T` declares exactly `domain` before the shared dimensions and
    /// managed columns, each physical column once.
    fn assert_schema<T: DomainTable>(domain: &[&str]) {
        let schema = T::schema();
        let authored = T::arrow_fields();
        let declared: Vec<String> = authored[..authored.len() - SHARED_DIMENSIONS.len()]
            .iter()
            .map(|field| spelled(&schema, field.name()))
            .collect();
        assert_eq!(declared, domain, "{}", T::NAME);
        for managed in [
            "workload_card_uid: Utf8?",
            "subject_card_uid: Utf8?",
            "run_id: Utf8?",
            "sub_principal_id: Utf8",
            "act_principal_id: Utf8",
            "wyrd_request_id: Utf8",
            "wyrd_ingested_at: Timestamp",
        ] {
            let name = managed.split(':').next().expect("a column name");
            assert_eq!(spelled(&schema, name), managed, "{}", T::NAME);
        }
        for dimension in SHARED_DIMENSIONS {
            assert_eq!(
                spelled(&schema, dimension),
                format!("{dimension}: Utf8?"),
                "{}",
                T::NAME
            );
        }
        let names: BTreeSet<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
        assert_eq!(
            names.len(),
            schema.fields().len(),
            "{} repeats a column",
            T::NAME
        );
        assert!(!names.contains("tenant_id") && !names.contains("data_tenant_id"));
        let registered = builtin_table(T::NAMESPACE, T::NAME).expect("the table is a built-in");
        assert!(registered.fenced_only, "{} is fenced", T::NAME);
    }

    /// Spell `T`'s layout as `time | sort keys | blooms`.
    fn layout<T: DomainTable>() -> String {
        let layout = T::physical_layout();
        let partitions: Vec<String> = layout
            .partition_by
            .iter()
            .map(|field| format!("{:?}({})", field.transform, field.column))
            .collect();
        let sorts: Vec<String> = layout
            .sort_keys
            .iter()
            .map(|key| format!("{} {:?}", key.column, key.direction))
            .collect();
        format!(
            "{} | {} | {}",
            partitions.join(","),
            sorts.join(", "),
            layout.bloom_columns.join(", ")
        )
    }

    /// Spell the fields of a list-of-struct column as `name` with `?` when
    /// nullable.
    fn elements(list: &DataType) -> Vec<String> {
        let DataType::List(item) = list else {
            panic!("the column is a list");
        };
        let DataType::Struct(fields) = item.data_type() else {
            panic!("an element is a struct");
        };
        fields
            .iter()
            .map(|field| {
                format!(
                    "{}{}",
                    field.name(),
                    if field.is_nullable() { "?" } else { "" }
                )
            })
            .collect()
    }

    /// The five tracking tables are registered built-ins with exactly the
    /// approved columns, types, nullability and physical layouts, and inherit
    /// the shared dimensions and managed columns once.
    ///
    /// # Panics
    /// Panics when a table drifts from the approved schema or layout.
    #[test]
    fn tracking_tables_match_the_approved_schema() {
        assert_schema::<RunsTable>(&[
            "experiment_card_uid: Utf8",
            "experiment_name: Utf8",
            "experiment_version: Utf8",
            "run_sequence: Int64",
            "run_name: Utf8?",
            "parent_run_id: Utf8?",
            "status: Utf8",
            "started_at: Timestamp",
            "ended_at: Timestamp?",
            "description: Utf8?",
            "labels: Variant",
            "source_repository_uid: Utf8?",
            "source_repository_name: Utf8?",
            "source_repository_version: Utf8?",
            "source_commit: Utf8?",
            "source_uri: Utf8?",
            "source_dirty: Boolean?",
            "hardware_enabled: Boolean",
            "hardware_limitations: List",
            "closed_sequence: Int64?",
            "expected_parameter_count: Int64?",
            "expected_metric_rows: Int64?",
            "expected_hardware_rows: Int64?",
            "expected_association_rows: Int64?",
            "table_outputs: List",
        ]);
        assert_eq!(
            elements(&RunsTable::hardware_limitations_type()),
            ["producer_id?", "measurement", "reason", "observed_at"]
        );
        assert_eq!(
            elements(&RunsTable::table_outputs_type()),
            ["name", "table_uid", "table_name", "expected_rows?"]
        );
        let child = [
            "experiment_card_uid: Utf8",
            "run_started_at: Timestamp",
            "run_sequence: Int64",
        ];
        let with_child = |own: &[&'static str]| [&child[..], own].concat();
        assert_schema::<ParametersTable>(&with_child(&[
            "name: Utf8",
            "value_type: Utf8",
            "value_int: Int64?",
            "value_float: Float64?",
            "value_string: Utf8?",
            "value_bool: Boolean?",
            "value_json: Variant?",
        ]));
        assert_schema::<MetricsTable>(&with_child(&[
            "record_ordinal: Int64",
            "name: Utf8",
            "value: Float64",
            "step: Int64",
            "observed_at: Timestamp",
        ]));
        assert_schema::<HardwareTable>(&with_child(&[
            "record_ordinal: Int64",
            "producer_id: Utf8",
            "name: Utf8",
            "value: Float64",
            "observed_at: Timestamp",
            "unit: Utf8",
            "scope: Utf8",
            "resource_key: Utf8?",
            "sample_interval_ms: Int64?",
        ]));
        assert_schema::<AssociationsTable>(&with_child(&[
            "record_ordinal: Int64",
            "card_uid: Utf8",
            "card_kind: Utf8",
            "card_name: Utf8",
            "card_version: Utf8",
            "role: Utf8",
            "context: Utf8?",
            "logical_path: Utf8?",
        ]));
    }

    /// Each tracking table partitions daily on its canonical time column and
    /// declares the approved sort keys and complete Bloom list, which the
    /// catalog's one layout validator accepts.
    ///
    /// # Panics
    /// Panics when a layout drifts or fails validation.
    #[test]
    fn tracking_tables_declare_the_approved_layouts() {
        assert_eq!(
            layout::<RunsTable>(),
            "Day(started_at) | experiment_card_uid Asc, started_at Desc, run_id Asc, \
             run_sequence Desc | experiment_card_uid, experiment_name, run_id, parent_run_id, \
             source_repository_uid"
        );
        assert_eq!(
            layout::<ParametersTable>(),
            "Day(run_started_at) | experiment_card_uid Asc, name Asc, run_id Asc | \
             experiment_card_uid, run_id, name, value_string"
        );
        assert_eq!(
            layout::<MetricsTable>(),
            "Day(observed_at) | experiment_card_uid Asc, name Asc, run_id Asc, step Desc | \
             experiment_card_uid, run_id, name"
        );
        assert_eq!(
            layout::<HardwareTable>(),
            "Day(observed_at) | experiment_card_uid Asc, run_id Asc, producer_id Asc, \
             observed_at Asc | experiment_card_uid, run_id, name, producer_id, resource_key"
        );
        assert_eq!(
            layout::<AssociationsTable>(),
            "Day(run_started_at) | experiment_card_uid Asc, run_id Asc, logical_path Asc, \
             run_sequence Desc | experiment_card_uid, run_id, card_uid, card_name, logical_path"
        );
        for (name, layout) in [
            ("runs", RunsTable::physical_layout()),
            ("parameters", ParametersTable::physical_layout()),
            ("metrics", MetricsTable::physical_layout()),
            ("hardware", HardwareTable::physical_layout()),
            ("associations", AssociationsTable::physical_layout()),
        ] {
            assert!(
                layout
                    .sort_keys
                    .iter()
                    .all(|key| key.null_order == NullOrderWire::Last),
                "{name} sorts nulls last"
            );
        }
    }
}
