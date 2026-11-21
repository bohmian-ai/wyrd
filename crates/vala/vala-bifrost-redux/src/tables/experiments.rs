//! `bifrost.experiments.*` — Experiment tracking history.
//!
//! Four append-only tables hold what Runs record: lifecycle and metadata
//! revisions, immutable parameters, metric observations, and Card
//! associations. This module owns their authored schemas and physical
//! layouts only; the server stages every row through Scribe under a durable
//! batch fence and reads them back through Oracle. Every row names its exact
//! Experiment in `experiment_card_uid` and its Run in the managed `run_id`.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Fields};
use wyrd_spec::vala::api::PhysicalLayoutWire;
use wyrd_spec::vala::managed_columns::WYRD_INGESTED_AT;
use wyrd_types::variant::variant_field;

use crate::tables::fields::{boolean, float64, int64, ts_us_utc, utf8};
use crate::tables::{DomainTable, attributed_layout, daily_layout, with_shared_dimensions};

/// Column naming the exact Experiment version a row belongs to.
pub const EXPERIMENT_CARD_UID: &str = "experiment_card_uid";
/// Column holding the accepted Run operation a row was recorded by.
pub const RUN_SEQUENCE: &str = "run_sequence";
/// Column holding a row's stable position within its operation.
pub const RECORD_ORDINAL: &str = "record_ordinal";

/// `bifrost.experiments.runs` — one row per accepted lifecycle or metadata
/// revision of a Run.
///
/// Each revision carries the Run's whole current state, so the row with the
/// highest `run_sequence` is the Run as recorded. `status` is `running`,
/// `finished`, `failed`, or `killed`; `started_at` and `ended_at` are
/// server instants. `closed_sequence` is set on the terminal revision and
/// names the last operation the Run accepted. The terminal revision also
/// carries what that history holds: `expected_parameter_count` distinct
/// parameter names, `expected_metric_rows` metric observation rows, and
/// `expected_association_rows` association rows, each null while the Run
/// runs and nonnegative, zero included, once it ended. A reader holds the
/// complete history only when the rows visible through `closed_sequence`
/// match all three. `labels` is the
/// current label map; the `source_*` columns record where the producing code
/// came from and are never fetched. `hardware_enabled` and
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
            int64(RUN_SEQUENCE, false),
            utf8("run_name", true),
            utf8("parent_run_id", true),
            utf8("status", false),
            ts_us_utc("started_at", false),
            ts_us_utc("ended_at", true),
            int64("closed_sequence", true),
            int64("expected_parameter_count", true),
            int64("expected_metric_rows", true),
            int64("expected_association_rows", true),
            utf8("description", true),
            variant_field("labels", false),
            utf8("source_repository_uid", true),
            utf8("source_commit", true),
            utf8("source_uri", true),
            boolean("source_dirty", true),
            boolean("hardware_enabled", false),
            Field::new(
                "hardware_limitations",
                Self::hardware_limitations_type(),
                false,
            ),
        ])
    }

    /// Daily partitions on `started_at`, attribution-sorted, Bloom-pruned on
    /// the shared attribution set, whose `run_id` selects one Run, and the
    /// Experiment a search reads.
    fn physical_layout() -> PhysicalLayoutWire {
        attributed_layout(daily_layout, "started_at", &[EXPERIMENT_CARD_UID])
    }
}

/// `bifrost.experiments.parameters` — one row per parameter a Run fixed.
///
/// Logical identity is the Run and `name`. `value` is the typed parameter
/// value in its tagged wire form, so scalar and JSON types survive. The
/// server refuses a different value for a recorded name before staging, so
/// this table holds accepted facts only.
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
        with_shared_dimensions(vec![
            utf8(EXPERIMENT_CARD_UID, false),
            int64(RUN_SEQUENCE, false),
            utf8("name", false),
            variant_field("value", false),
        ])
    }

    /// Daily partitions on the ingestion instant, the table's only time,
    /// attribution-sorted, Bloom-pruned on the shared attribution set and
    /// the Experiment.
    fn physical_layout() -> PhysicalLayoutWire {
        attributed_layout(daily_layout, WYRD_INGESTED_AT, &[EXPERIMENT_CARD_UID])
    }
}

/// `bifrost.experiments.metrics` — one row per metric observation.
///
/// Retry identity is the Run, `run_sequence`, and `record_ordinal`; repeated
/// observations are distinct rows. `value` is finite, `step` nonnegative,
/// and `observed_at` the producer's observation instant. `model_card_uid`
/// and `data_card_uid` are the exact measurement context. Hardware
/// measurements share the table and add `producer_id`, `unit`, `scope`,
/// `sample_interval_ms`, and `resource_key`, which keep different producers,
/// cores, and interfaces in separate series.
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
        with_shared_dimensions(vec![
            utf8(EXPERIMENT_CARD_UID, false),
            int64(RUN_SEQUENCE, false),
            int64(RECORD_ORDINAL, false),
            utf8("name", false),
            float64("value", false),
            int64("step", false),
            ts_us_utc("observed_at", false),
            utf8("model_card_uid", true),
            utf8("data_card_uid", true),
            utf8("producer_id", true),
            utf8("unit", true),
            utf8("scope", true),
            int64("sample_interval_ms", true),
            utf8("resource_key", true),
        ])
    }

    /// Daily partitions on `observed_at`, attribution-sorted, Bloom-pruned
    /// on the shared attribution set, the Experiment, and the metric name a
    /// history read selects.
    fn physical_layout() -> PhysicalLayoutWire {
        attributed_layout(daily_layout, "observed_at", &[EXPERIMENT_CARD_UID, "name"])
    }
}

/// `bifrost.experiments.associations` — one row per Card a Run consumed or
/// produced.
///
/// `card_uid` is the exact associated version and `card_kind` its kind;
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
        with_shared_dimensions(vec![
            utf8(EXPERIMENT_CARD_UID, false),
            int64(RUN_SEQUENCE, false),
            int64(RECORD_ORDINAL, false),
            utf8("card_uid", false),
            utf8("card_kind", false),
            utf8("role", false),
            utf8("context", true),
            utf8("logical_path", true),
        ])
    }

    /// Daily partitions on the ingestion instant, the table's only time,
    /// attribution-sorted, Bloom-pruned on the shared attribution set, the
    /// Experiment, and the associated Card a search filters by.
    fn physical_layout() -> PhysicalLayoutWire {
        attributed_layout(
            daily_layout,
            WYRD_INGESTED_AT,
            &[EXPERIMENT_CARD_UID, "card_uid"],
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use arrow::datatypes::{DataType, SchemaRef, TimeUnit};
    use wyrd_types::variant::is_variant;

    use super::{AssociationsTable, MetricsTable, ParametersTable, RunsTable};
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

    /// The four tracking tables are registered built-ins with exactly the
    /// approved columns, types, and nullability, and inherit the shared
    /// dimensions and managed columns once.
    ///
    /// # Panics
    /// Panics when a table drifts from the approved schema.
    #[test]
    fn tracking_tables_match_the_approved_schema() {
        assert_schema::<RunsTable>(&[
            "experiment_card_uid: Utf8",
            "run_sequence: Int64",
            "run_name: Utf8?",
            "parent_run_id: Utf8?",
            "status: Utf8",
            "started_at: Timestamp",
            "ended_at: Timestamp?",
            "closed_sequence: Int64?",
            "expected_parameter_count: Int64?",
            "expected_metric_rows: Int64?",
            "expected_association_rows: Int64?",
            "description: Utf8?",
            "labels: Variant",
            "source_repository_uid: Utf8?",
            "source_commit: Utf8?",
            "source_uri: Utf8?",
            "source_dirty: Boolean?",
            "hardware_enabled: Boolean",
            "hardware_limitations: List",
        ]);
        let DataType::List(item) = RunsTable::hardware_limitations_type() else {
            panic!("hardware limitations are a list");
        };
        let DataType::Struct(limitation) = item.data_type() else {
            panic!("a hardware limitation is a struct");
        };
        let limitation: Vec<String> = limitation
            .iter()
            .map(|field| {
                format!(
                    "{}{}",
                    field.name(),
                    if field.is_nullable() { "?" } else { "" }
                )
            })
            .collect();
        assert_eq!(
            limitation,
            ["producer_id?", "measurement", "reason", "observed_at"]
        );
        assert_schema::<ParametersTable>(&[
            "experiment_card_uid: Utf8",
            "run_sequence: Int64",
            "name: Utf8",
            "value: Variant",
        ]);
        assert_schema::<MetricsTable>(&[
            "experiment_card_uid: Utf8",
            "run_sequence: Int64",
            "record_ordinal: Int64",
            "name: Utf8",
            "value: Float64",
            "step: Int64",
            "observed_at: Timestamp",
            "model_card_uid: Utf8?",
            "data_card_uid: Utf8?",
            "producer_id: Utf8?",
            "unit: Utf8?",
            "scope: Utf8?",
            "sample_interval_ms: Int64?",
            "resource_key: Utf8?",
        ]);
        assert_schema::<AssociationsTable>(&[
            "experiment_card_uid: Utf8",
            "run_sequence: Int64",
            "record_ordinal: Int64",
            "card_uid: Utf8",
            "card_kind: Utf8",
            "role: Utf8",
            "context: Utf8?",
            "logical_path: Utf8?",
        ]);
    }
}
