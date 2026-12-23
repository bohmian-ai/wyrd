//! `bifrost.experiments.*` — Experiment tracking history.
//!
//! Six append-only tables hold what Runs record: lifecycle and metadata
//! revisions (`runs`), parameters (`parameters`), user metric observations
//! (`metrics`), simplified hardware measurements (`hardware`), file/plot and
//! native table output references (`artifacts`), and registered Card links
//! (`run_cards`). This module owns their authored schemas and physical
//! layouts only; the server stages every row through Scribe under a durable
//! batch fence and reads them back through Oracle. Every row names its exact
//! Experiment in `experiment_card_uid` and its Run in the managed `run_id`;
//! child tables that partition on Run start also carry `run_started_at`.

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
/// Column on Run-start-partitioned child rows holding the Run's server start
/// instant.
pub const RUN_STARTED_AT: &str = "run_started_at";

/// Columns Run-start-partitioned child tables declare first: the exact
/// Experiment, the Run's start instant, and the accepted operation that
/// recorded the row.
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
/// `started_at` and `ended_at` are server instants; `recorded_at` is when the
/// revision was recorded. `closed_sequence` is set on the terminal revision
/// and names the last operation the Run accepted. `labels` is the current
/// label map. `hardware_enabled` and `hardware_limitations` record the
/// producer's sampler state.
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
}

impl DomainTable for RunsTable {
    /// Lives in `bifrost.experiments`.
    const NAMESPACE: &'static str = "experiments";
    /// Table segment of the fixed `bifrost.experiments.runs` FQN.
    const NAME: &'static str = "runs";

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
            ts_us_utc("recorded_at", false),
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

/// `bifrost.experiments.parameters` — one row per parameter a Run recorded.
///
/// Logical identity is the Run and `name`; the earliest recorded row
/// (lowest `run_sequence`) wins on read. `value_type` is the parameter's
/// wire discriminator (`int`, `float`, `str`, `bool` or `json`) and
/// exactly its slot is set: integers keep their full Int64 range, and a JSON
/// value, JSON null included, is held structured in `value_json`.
pub struct ParametersTable;

impl DomainTable for ParametersTable {
    /// Lives in `bifrost.experiments`.
    const NAMESPACE: &'static str = "experiments";
    /// Table segment of the fixed `bifrost.experiments.parameters` FQN.
    const NAME: &'static str = "parameters";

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
    /// series is adjacent across its Runs, newest step and observation first;
    /// Blooms on the Experiment, Run and metric name a history or ranking
    /// selects.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            "observed_at",
            vec![
                sort_asc(EXPERIMENT_CARD_UID),
                sort_asc("name"),
                sort_asc(RUN_ID),
                sort_desc("step"),
                sort_desc("observed_at"),
            ],
            &[EXPERIMENT_CARD_UID, RUN_ID, "name"],
        )
    }
}

/// `bifrost.experiments.hardware` — one row per hardware measurement.
///
/// Retry identity and stable pagination tie are the Run, `run_sequence`, and
/// `record_ordinal`. Measurement names preserve host, process, core, and
/// interface identity without separate metadata columns. Hardware never
/// appears in user metric history or ranking.
pub struct HardwareTable;

impl DomainTable for HardwareTable {
    /// Lives in `bifrost.experiments`.
    const NAMESPACE: &'static str = "experiments";
    /// Table segment of the fixed `bifrost.experiments.hardware` FQN.
    const NAME: &'static str = "hardware";

    /// Authored columns in order; managed columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        with_shared_dimensions(vec![
            utf8(EXPERIMENT_CARD_UID, false),
            int64(RUN_SEQUENCE, false),
            int64(RECORD_ORDINAL, false),
            utf8("name", false),
            float64("value", false),
            ts_us_utc("observed_at", false),
        ])
    }

    /// Daily partitions on `observed_at`, sorted so one Run's samples are
    /// adjacent in observation order; Blooms on the Experiment, Run, and
    /// measurement name a chart selects.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            "observed_at",
            vec![sort_asc(RUN_ID), sort_asc("observed_at")],
            &[EXPERIMENT_CARD_UID, RUN_ID, "name"],
        )
    }
}

/// `bifrost.experiments.artifacts` — one row per file/plot or native table
/// output reference recorded by a Run.
///
/// `path` is the Run-relative logical output name and `kind` is `file` or
/// `table`. File rows populate `storage_path` (joining
/// `bifrost.storage.objects.storage_path`); table rows populate `table_uid`
/// and `table_name`. The other kind's reference fields are null. Reusing a
/// path keeps earlier rows: the row with the greatest `(run_sequence,
/// record_ordinal)` is the path's current selection.
pub struct ArtifactsTable;

impl DomainTable for ArtifactsTable {
    /// Lives in `bifrost.experiments`.
    const NAMESPACE: &'static str = "experiments";
    /// Table segment of the fixed `bifrost.experiments.artifacts` FQN.
    const NAME: &'static str = "artifacts";

    /// Authored columns in order; managed columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        child_fields(vec![
            int64(RECORD_ORDINAL, false),
            utf8("path", false),
            utf8("kind", false),
            utf8("storage_path", true),
            utf8("table_uid", true),
            utf8("table_name", true),
            ts_us_utc("recorded_at", false),
        ])
    }

    /// Daily partitions on the Run's start, sorted so one Run's output paths
    /// are adjacent; Blooms on the Run and physical storage path.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            RUN_STARTED_AT,
            vec![
                sort_asc(EXPERIMENT_CARD_UID),
                sort_asc(RUN_ID),
                sort_asc("path"),
            ],
            &[RUN_ID, "storage_path"],
        )
    }
}

/// `bifrost.experiments.run_cards` — one row per registered Card linked to a
/// Run.
///
/// `card_uid` is the exact registered version and `card_kind`, `card_name`,
/// and `card_version` its readable identity.
pub struct RunCardsTable;

impl DomainTable for RunCardsTable {
    /// Lives in `bifrost.experiments`.
    const NAMESPACE: &'static str = "experiments";
    /// Table segment of the fixed `bifrost.experiments.run_cards` FQN.
    const NAME: &'static str = "run_cards";

    /// Authored columns in order; managed columns are appended by the catalog.
    fn arrow_fields() -> Vec<Field> {
        child_fields(vec![
            utf8("card_uid", false),
            utf8("card_kind", false),
            utf8("card_name", false),
            utf8("card_version", false),
            ts_us_utc("recorded_at", false),
        ])
    }

    /// Daily partitions on the Run's start, sorted by Experiment and Run;
    /// Blooms on the Run and linked Card UID.
    fn physical_layout() -> PhysicalLayoutWire {
        daily_layout(
            RUN_STARTED_AT,
            vec![sort_asc(EXPERIMENT_CARD_UID), sort_asc(RUN_ID)],
            &[RUN_ID, "card_uid"],
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
    use wyrd_spec::vala::api::NullOrderWire;
    use wyrd_types::variant::is_variant;

    use super::{
        ArtifactsTable, HardwareTable, MetricsTable, ParametersTable, RunCardsTable, RunsTable,
    };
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
        builtin_table(T::NAMESPACE, T::NAME).expect("the table is a built-in");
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

    /// The six tracking tables are registered built-ins with exactly the
    /// approved columns, types, nullability and physical layouts, and inherit
    /// the shared dimensions and managed columns once. The retired
    /// `associations` table is absent.
    ///
    /// # Panics
    /// Panics when a table drifts from the approved schema or layout.
    #[test]
    fn tracking_tables_match_the_approved_schema() {
        assert!(
            builtin_table("experiments", "associations").is_none(),
            "associations table is retired"
        );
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
            "recorded_at: Timestamp",
        ]);
        assert_eq!(
            elements(&RunsTable::hardware_limitations_type()),
            ["producer_id?", "measurement", "reason", "observed_at"]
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
        assert_schema::<HardwareTable>(&[
            "experiment_card_uid: Utf8",
            "run_sequence: Int64",
            "record_ordinal: Int64",
            "name: Utf8",
            "value: Float64",
            "observed_at: Timestamp",
        ]);
        assert_schema::<ArtifactsTable>(&with_child(&[
            "record_ordinal: Int64",
            "path: Utf8",
            "kind: Utf8",
            "storage_path: Utf8?",
            "table_uid: Utf8?",
            "table_name: Utf8?",
            "recorded_at: Timestamp",
        ]));
        assert_schema::<RunCardsTable>(&with_child(&[
            "card_uid: Utf8",
            "card_kind: Utf8",
            "card_name: Utf8",
            "card_version: Utf8",
            "recorded_at: Timestamp",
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
            "Day(observed_at) | experiment_card_uid Asc, name Asc, run_id Asc, step Desc, \
             observed_at Desc | experiment_card_uid, run_id, name"
        );
        assert_eq!(
            layout::<HardwareTable>(),
            "Day(observed_at) | run_id Asc, observed_at Asc | experiment_card_uid, run_id, name"
        );
        assert_eq!(
            layout::<ArtifactsTable>(),
            "Day(run_started_at) | experiment_card_uid Asc, run_id Asc, path Asc | \
             run_id, storage_path"
        );
        assert_eq!(
            layout::<RunCardsTable>(),
            "Day(run_started_at) | experiment_card_uid Asc, run_id Asc | run_id, card_uid"
        );
        for (name, layout) in [
            ("runs", RunsTable::physical_layout()),
            ("parameters", ParametersTable::physical_layout()),
            ("metrics", MetricsTable::physical_layout()),
            ("hardware", HardwareTable::physical_layout()),
            ("artifacts", ArtifactsTable::physical_layout()),
            ("run_cards", RunCardsTable::physical_layout()),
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
