//! Tracking history in the five `bifrost.experiments` tables.
//!
//! [`Operation`] projects what one accepted Run operation records into the
//! rows of each table. [`HistoryReader`] is the one owner of every recorded
//! read: it selects, filters, orders and pages Runs, decides whether a
//! recording is complete, and reads a Run's revision and history, all in
//! Bifrost under the tenant's SYSTEM principal after the caller's own
//! authorization. Nothing here decides whether an operation is accepted: the
//! Run's write coordination does, before any row is staged, and no read here
//! consults it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arrow::array::{
    Array as _, ArrayRef, AsArray as _, BooleanArray, Float64Array, Int64Array, ListArray,
    RecordBatch, StringArray, StructArray, TimestampMicrosecondArray, new_null_array,
};
use arrow::buffer::OffsetBuffer;
use arrow::datatypes::{DataType, Field, Float64Type, Int64Type, Schema, TimestampMicrosecondType};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::tables::DomainTable;
use vala_bifrost_redux::tables::experiments::{
    AssociationsTable, EXPERIMENT_CARD_UID, HardwareTable, MetricsTable, ParametersTable,
    RECORD_ORDINAL, RUN_SEQUENCE, RUN_STARTED_AT, RunsTable,
};
use vala_bifrost_redux::tables::storage::{ObjectOrigin, ObjectState, ObjectsTable};
use wyrd_queue::variant::{EncodedVariant, VariantColumnBuilder, variant_cell_to_json};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::card::ParameterValue;
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{
    CardRole, Comparison, HardwareLimitation, HardwareMeasurement, Metric, MetricHistoryOrder,
    Parameter, RunStatus, RunTableOutput, SortDirection,
};
use wyrd_spec::metadata::Labels;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam, QueryTerminalOutcome};
use wyrd_spec::vala::managed_columns::{
    RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID, WYRD_INGESTED_AT,
};
use wyrd_sql::queries::auth::service_accounts::system_principal_id;

use crate::query::scheduled::ScheduledQueryCaller;
use crate::state::AppState;
use crate::verification::authority::SystemReadAuthority;
use crate::verification::inputs::TABLE_NOT_FOUND;

/// One accepted Run operation, the identity every row it records carries.
#[derive(Debug, Clone, Copy)]
pub(super) struct Operation<'a> {
    /// The Run.
    pub run_id: Uuid,
    /// The Run's exact Experiment version.
    pub experiment_uid: &'a str,
    /// When the Run started, which every child row carries.
    pub started_at: DateTime<Utc>,
    /// The operation's accepted sequence.
    pub sequence: i64,
}

/// One metric observation with its observation instant.
#[derive(Debug, Clone)]
pub(super) struct MetricRow<'a> {
    /// The observation.
    pub metric: &'a Metric,
    /// When the producer observed it.
    pub observed_at: DateTime<Utc>,
}

/// One Card association resolved to its exact Card version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AssociationRow {
    /// The associated Card version.
    pub associated_card_uid: String,
    /// The associated Card's kind, as its wire name.
    pub card_kind: String,
    /// The associated Card's registered name.
    pub card_name: String,
    /// The associated Card's registered version.
    pub card_version: String,
    /// Whether the Run consumed or produced the Card.
    pub role: CardRole,
    /// The user's purpose for the Card.
    pub context: Option<String>,
    /// Run-relative path of a named output.
    pub path: Option<String>,
}

/// What a terminal revision says the Run's complete history holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Completion {
    /// Sequence of the terminal operation, the last one the Run accepted.
    pub closed_sequence: i64,
    /// Distinct parameter names the Run fixed.
    pub parameters: i64,
    /// Metric observation rows the Run recorded, repeated samples included.
    pub metric_rows: i64,
    /// Hardware measurement rows the Run recorded.
    pub hardware_rows: i64,
    /// Association rows the Run recorded, superseded outputs included.
    pub association_rows: i64,
}

/// The whole current state of a Run, as one revision records it and a read
/// decodes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Revision {
    /// Registered name of the Run's exact Experiment.
    pub experiment_name: String,
    /// Registered version of the Run's exact Experiment.
    pub experiment_version: String,
    /// Display name.
    pub run_name: Option<String>,
    /// Parent Run of a child trial.
    pub parent_run_id: Option<Uuid>,
    /// Lifecycle status.
    pub status: RunStatus,
    /// When the Run started.
    pub started_at: DateTime<Utc>,
    /// When the Run ended.
    pub ended_at: Option<DateTime<Utc>>,
    /// What the complete history holds, on a terminal revision only.
    pub completion: Option<Completion>,
    /// Description.
    pub description: Option<String>,
    /// Current labels.
    pub labels: Labels,
    /// Exact Repository version the producing code came from.
    pub source_repository_uid: Option<String>,
    /// Registered name of that Repository.
    pub source_repository_name: Option<String>,
    /// Registered version of that Repository.
    pub source_repository_version: Option<String>,
    /// Producing commit.
    pub source_commit: Option<String>,
    /// Producing source location, recorded and never fetched.
    pub source_uri: Option<String>,
    /// Whether the producing tree had uncommitted changes.
    pub source_dirty: Option<bool>,
    /// Whether the producer sampled hardware.
    pub hardware_enabled: bool,
    /// Measurements the producer reported unavailable.
    pub hardware_limitations: Vec<HardwareLimitation>,
    /// Native table outputs the Run has bound.
    pub table_outputs: Vec<RunTableOutput>,
}

/// One Run as Bifrost currently shows it: its latest visible revision and
/// whether its whole recording is visible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecordedRun {
    /// The Run.
    pub run_id: Uuid,
    /// The Run's exact Experiment version.
    pub experiment_uid: String,
    /// The latest visible revision.
    pub revision: Revision,
    /// Whether every row the terminal revision expects is visible.
    pub complete: bool,
}

/// A row that cannot be built or read, as an internal error.
fn internal(error: impl std::fmt::Display) -> WyrdError {
    WyrdError::internal(format!("experiment history: {error}"))
}

/// A UTC microsecond column of `instants`.
fn instants(instants: impl IntoIterator<Item = Option<DateTime<Utc>>>) -> ArrayRef {
    let micros: TimestampMicrosecondArray = instants
        .into_iter()
        .map(|instant| instant.map(|instant| instant.timestamp_micros()))
        .collect();
    Arc::new(micros.with_timezone("+00:00"))
}

/// A text column of `values`.
fn texts<'v>(values: impl IntoIterator<Item = Option<&'v str>>) -> ArrayRef {
    Arc::new(values.into_iter().collect::<StringArray>())
}

/// A Variant column holding each of `values` as JSON.
///
/// # Errors
/// Returns an internal error when a value does not serialize or encode.
fn variants<T: serde::Serialize>(values: &[T]) -> Result<ArrayRef, WyrdError> {
    let mut column = VariantColumnBuilder::with_capacity(values.len());
    for value in values {
        let json = serde_json::to_value(value).map_err(internal)?;
        let encoded =
            EncodedVariant::from_json(&json).map_err(|error| internal(format!("{error:?}")))?;
        column.append(&encoded);
    }
    Ok(column.finish())
}

impl Operation<'_> {
    /// `rows` rows of table `T` in its staged schema: the Run, Experiment,
    /// Run start and sequence columns, each column `column` supplies, and
    /// nulls for the rest.
    ///
    /// # Errors
    /// Returns an internal error when a column does not fit the table.
    fn batch<T: DomainTable>(
        &self,
        rows: usize,
        mut column: impl FnMut(&str) -> Result<Option<ArrayRef>, WyrdError>,
    ) -> Result<RecordBatch, WyrdError> {
        let mut fields = T::arrow_fields();
        fields.extend(
            [WORKLOAD_CARD_UID, SUBJECT_CARD_UID, RUN_ID]
                .map(|name| Field::new(name, DataType::Utf8, true)),
        );
        let run_id = self.run_id.to_string();
        let columns = fields
            .iter()
            .map(|field| {
                Ok(match field.name().as_str() {
                    RUN_ID => texts(std::iter::repeat_n(Some(run_id.as_str()), rows)),
                    EXPERIMENT_CARD_UID => {
                        texts(std::iter::repeat_n(Some(self.experiment_uid), rows))
                    }
                    RUN_SEQUENCE => Arc::new(Int64Array::from(vec![self.sequence; rows])),
                    RUN_STARTED_AT => instants(std::iter::repeat_n(Some(self.started_at), rows)),
                    name => match column(name)? {
                        Some(column) => column,
                        None => new_null_array(field.data_type(), rows),
                    },
                })
            })
            .collect::<Result<Vec<ArrayRef>, WyrdError>>()?;
        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).map_err(internal)
    }

    /// A zero-based ordinal column of `rows` rows.
    fn ordinals(rows: usize) -> ArrayRef {
        Arc::new(
            (0..rows)
                .map(|ordinal| i64::try_from(ordinal).ok())
                .collect::<Int64Array>(),
        )
    }

    /// The operation's metric observations, in request order.
    ///
    /// # Errors
    /// Returns an internal error when the rows cannot be built.
    pub(super) fn metrics(&self, metrics: &[MetricRow<'_>]) -> Result<RecordBatch, WyrdError> {
        self.batch::<MetricsTable>(metrics.len(), |name| {
            Ok(Some(match name {
                RECORD_ORDINAL => Self::ordinals(metrics.len()),
                "name" => texts(metrics.iter().map(|row| Some(row.metric.name()))),
                "value" => Arc::new(Float64Array::from_iter_values(
                    metrics.iter().map(|row| row.metric.value()),
                )),
                "step" => Arc::new(Int64Array::from_iter_values(
                    metrics.iter().map(|row| row.metric.step()),
                )),
                "observed_at" => instants(metrics.iter().map(|row| Some(row.observed_at))),
                _ => return Ok(None),
            }))
        })
    }

    /// The parameters the operation fixed, each value in the one slot its
    /// type selects: an integer never passes through a float, and a JSON
    /// value, JSON null included, stays structured.
    ///
    /// # Errors
    /// Returns an internal error when a value cannot be encoded.
    pub(super) fn parameters(&self, parameters: &[&Parameter]) -> Result<RecordBatch, WyrdError> {
        let values = || parameters.iter().map(|parameter| parameter.value());
        self.batch::<ParametersTable>(parameters.len(), |name| {
            Ok(Some(match name {
                "name" => texts(parameters.iter().map(|parameter| Some(parameter.name()))),
                "value_type" => texts(values().map(|value| Some(value.type_name()))),
                "value_int" => Arc::new(
                    values()
                        .map(|value| match value {
                            ParameterValue::Int(value) => Some(*value),
                            _ => None,
                        })
                        .collect::<Int64Array>(),
                ),
                "value_float" => Arc::new(
                    values()
                        .map(|value| match value {
                            ParameterValue::Float(value) => Some(*value),
                            _ => None,
                        })
                        .collect::<Float64Array>(),
                ),
                "value_string" => texts(values().map(|value| match value {
                    ParameterValue::Str(value) => Some(value.as_str()),
                    _ => None,
                })),
                "value_bool" => Arc::new(
                    values()
                        .map(|value| match value {
                            ParameterValue::Bool(value) => Some(*value),
                            _ => None,
                        })
                        .collect::<BooleanArray>(),
                ),
                "value_json" => {
                    let mut column = VariantColumnBuilder::with_capacity(parameters.len());
                    for value in values() {
                        match value {
                            ParameterValue::Json(json) => column.append(
                                &EncodedVariant::from_json(json)
                                    .map_err(|error| internal(format!("{error:?}")))?,
                            ),
                            _ => column.append_null(),
                        }
                    }
                    column.finish()
                }
                _ => return Ok(None),
            }))
        })
    }

    /// The operation's hardware measurements, in request order.
    ///
    /// # Errors
    /// Returns an internal error when the rows cannot be built.
    pub(super) fn hardware(
        &self,
        measurements: &[HardwareMeasurement],
    ) -> Result<RecordBatch, WyrdError> {
        self.batch::<HardwareTable>(measurements.len(), |name| {
            Ok(Some(match name {
                RECORD_ORDINAL => Self::ordinals(measurements.len()),
                "producer_id" => texts(
                    measurements
                        .iter()
                        .map(|row| Some(row.producer_id.as_str())),
                ),
                "name" => texts(measurements.iter().map(|row| Some(row.name.as_str()))),
                "value" => Arc::new(Float64Array::from_iter_values(
                    measurements.iter().map(|row| row.value),
                )),
                "observed_at" => instants(measurements.iter().map(|row| Some(row.observed_at))),
                "unit" => texts(measurements.iter().map(|row| Some(row.unit.as_str()))),
                "scope" => texts(measurements.iter().map(|row| Some(row.scope.as_str()))),
                "resource_key" => texts(measurements.iter().map(|row| row.resource_key.as_deref())),
                "sample_interval_ms" => Arc::new(
                    measurements
                        .iter()
                        .map(|row| row.sample_interval_ms)
                        .collect::<Int64Array>(),
                ),
                _ => return Ok(None),
            }))
        })
    }

    /// The Cards the operation associated, in request order.
    ///
    /// # Errors
    /// Returns an internal error when the rows cannot be built.
    pub(super) fn associations(
        &self,
        associations: &[AssociationRow],
    ) -> Result<RecordBatch, WyrdError> {
        self.batch::<AssociationsTable>(associations.len(), |name| {
            Ok(Some(match name {
                RECORD_ORDINAL => Self::ordinals(associations.len()),
                "associated_card_uid" => texts(
                    associations
                        .iter()
                        .map(|row| Some(row.associated_card_uid.as_str())),
                ),
                "card_kind" => texts(associations.iter().map(|row| Some(row.card_kind.as_str()))),
                "card_name" => texts(associations.iter().map(|row| Some(row.card_name.as_str()))),
                "card_version" => texts(
                    associations
                        .iter()
                        .map(|row| Some(row.card_version.as_str())),
                ),
                "role" => texts(associations.iter().map(|row| Some(row.role.as_str()))),
                "context" => texts(associations.iter().map(|row| row.context.as_deref())),
                "logical_path" => texts(associations.iter().map(|row| row.path.as_deref())),
                _ => return Ok(None),
            }))
        })
    }

    /// The Run's state after the operation, as its one revision row.
    ///
    /// A terminal revision carries its closed sequence, all four expected
    /// totals and each table output's row total; a running one carries
    /// none of them.
    ///
    /// # Errors
    /// Returns an internal error when the row cannot be built.
    pub(super) fn revision(&self, revision: &Revision) -> Result<RecordBatch, WyrdError> {
        let parent = revision.parent_run_id.map(|parent| parent.to_string());
        let total = |of: fn(Completion) -> i64| -> ArrayRef {
            Arc::new(Int64Array::from(vec![revision.completion.map(of)]))
        };
        self.batch::<RunsTable>(1, |name| {
            Ok(Some(match name {
                "experiment_name" => texts([Some(revision.experiment_name.as_str())]),
                "experiment_version" => texts([Some(revision.experiment_version.as_str())]),
                "run_name" => texts([revision.run_name.as_deref()]),
                "parent_run_id" => texts([parent.as_deref()]),
                "status" => texts([Some(revision.status.as_str())]),
                "started_at" => instants([Some(revision.started_at)]),
                "ended_at" => instants([revision.ended_at]),
                "closed_sequence" => total(|completion| completion.closed_sequence),
                "expected_parameter_count" => total(|completion| completion.parameters),
                "expected_metric_rows" => total(|completion| completion.metric_rows),
                "expected_hardware_rows" => total(|completion| completion.hardware_rows),
                "expected_association_rows" => total(|completion| completion.association_rows),
                "description" => texts([revision.description.as_deref()]),
                "labels" => variants(&[&revision.labels])?,
                "source_repository_uid" => texts([revision.source_repository_uid.as_deref()]),
                "source_repository_name" => texts([revision.source_repository_name.as_deref()]),
                "source_repository_version" => {
                    texts([revision.source_repository_version.as_deref()])
                }
                "source_commit" => texts([revision.source_commit.as_deref()]),
                "source_uri" => texts([revision.source_uri.as_deref()]),
                "source_dirty" => Arc::new(BooleanArray::from(vec![revision.source_dirty])),
                "hardware_enabled" => Arc::new(BooleanArray::from(vec![revision.hardware_enabled])),
                "hardware_limitations" => limitations(&revision.hardware_limitations)?,
                "table_outputs" => table_outputs(&revision.table_outputs)?,
                _ => return Ok(None),
            }))
        })
    }
}

/// One row's `hardware_limitations` list.
///
/// # Errors
/// Returns an internal error when the list does not fit the column type.
fn limitations(limitations: &[HardwareLimitation]) -> Result<ArrayRef, WyrdError> {
    let DataType::List(item) = RunsTable::hardware_limitations_type() else {
        return Err(internal("hardware limitations are a list"));
    };
    let DataType::Struct(fields) = item.data_type().clone() else {
        return Err(internal("a hardware limitation is a struct"));
    };
    let columns = vec![
        texts(limitations.iter().map(|limit| limit.producer_id.as_deref())),
        texts(
            limitations
                .iter()
                .map(|limit| Some(limit.measurement.as_str())),
        ),
        texts(limitations.iter().map(|limit| Some(limit.reason.as_str()))),
        instants(limitations.iter().map(|limit| Some(limit.observed_at))),
    ];
    let items = StructArray::try_new(fields, columns, None).map_err(internal)?;
    let list = ListArray::try_new(
        item,
        OffsetBuffer::from_lengths([limitations.len()]),
        Arc::new(items),
        None,
    )
    .map_err(internal)?;
    Ok(Arc::new(list))
}

/// The output counts `runs` still need, by output table.
///
/// Only a Run whose other records are complete waits on its outputs. One
/// whose output names no dataset table or has no expected total can never
/// be shown complete, so it is marked pending here.
fn output_checks(runs: &mut [RecordedRun]) -> BTreeMap<String, Vec<OutputCheck>> {
    let mut checks: BTreeMap<String, Vec<OutputCheck>> = BTreeMap::new();
    for run in runs.iter_mut().filter(|run| run.complete) {
        let Some(completion) = run.revision.completion else {
            run.complete = false;
            continue;
        };
        for output in &run.revision.table_outputs {
            let table = TableRef::parse_fqn(&output.table_name)
                .filter(|table| table.namespace == BifrostNamespace::Datasets);
            match (table, output.expected_rows) {
                (Some(table), Some(expected)) => {
                    checks.entry(table.fqn()).or_default().push(OutputCheck {
                        run: run.run_id,
                        table_uid: output.table_uid.clone(),
                        experiment_uid: run.experiment_uid.clone(),
                        closed_sequence: completion.closed_sequence,
                        expected,
                    });
                }
                _ => run.complete = false,
            }
        }
    }
    checks
}

/// The query counting the rows output table `table` holds for each
/// checked Run's exact Experiment and Run through its closed sequence.
fn output_sql(table: &str, checks: &[OutputCheck]) -> (String, Binds) {
    let mut binds = Binds::default();
    let runs: Vec<String> = checks
        .iter()
        .map(|check| {
            format!(
                "({RUN_ID} = {} AND {EXPERIMENT_CARD_UID} = {} AND {RUN_SEQUENCE} <= {})",
                binds.text(&check.run.to_string()),
                binds.text(&check.experiment_uid),
                binds.bind(QueryParam::Int(check.closed_sequence))
            )
        })
        .collect();
    let sql = format!(
        "SELECT {RUN_ID}, count(*) AS seen FROM {table} WHERE {} GROUP BY {RUN_ID}",
        runs.join(" OR ")
    );
    (sql, binds)
}

/// Leave complete only the Runs whose rows `answer` counts are exactly
/// what `checks` expect from the table `registered` under the checked
/// name; `None`, an unreadable table, leaves every checked Run pending, and
/// so does a binding that names another identity than `registered`.
///
/// # Errors
/// Returns an internal error when a count row is malformed.
fn settle_outputs(
    runs: &mut [RecordedRun],
    checks: &[OutputCheck],
    registered: Option<Uuid>,
    answer: Option<&[RecordBatch]>,
) -> Result<(), WyrdError> {
    let mut seen = HashMap::new();
    for batch in answer.unwrap_or_default() {
        let counts = column(batch, "seen")?
            .as_primitive_opt::<Int64Type>()
            .ok_or_else(|| internal("an output count is not an integer"))?;
        for row in 0..batch.num_rows() {
            seen.insert(run(batch, row)?, counts.value(row));
        }
    }
    for check in checks {
        let counted = answer.and(Some(seen.get(&check.run).copied().unwrap_or(0)));
        let bound = Uuid::parse_str(&check.table_uid).ok();
        if (counted != Some(check.expected) || bound.is_none() || bound != registered)
            && let Some(run) = runs.iter_mut().find(|run| run.run_id == check.run)
        {
            run.complete = false;
        }
    }
    Ok(())
}

/// One row's `table_outputs` list.
///
/// # Errors
/// Returns an internal error when the list does not fit the column type.
fn table_outputs(outputs: &[RunTableOutput]) -> Result<ArrayRef, WyrdError> {
    let DataType::List(item) = RunsTable::table_outputs_type() else {
        return Err(internal("table outputs are a list"));
    };
    let DataType::Struct(fields) = item.data_type().clone() else {
        return Err(internal("a table output is a struct"));
    };
    let columns = vec![
        texts(outputs.iter().map(|output| Some(output.name.as_str()))),
        texts(outputs.iter().map(|output| Some(output.table_uid.as_str()))),
        texts(
            outputs
                .iter()
                .map(|output| Some(output.table_name.as_str())),
        ),
        Arc::new(
            outputs
                .iter()
                .map(|output| output.expected_rows)
                .collect::<Int64Array>(),
        ) as ArrayRef,
    ];
    let items = StructArray::try_new(fields, columns, None).map_err(internal)?;
    let list = ListArray::try_new(
        item,
        OffsetBuffer::from_lengths([outputs.len()]),
        Arc::new(items),
        None,
    )
    .map_err(internal)?;
    Ok(Arc::new(list))
}

/// One recorded metric observation.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RecordedMetric {
    /// Metric name.
    pub name: String,
    /// Observed value.
    pub value: f64,
    /// Training step.
    pub step: i64,
    /// When the producer observed it.
    pub observed_at: DateTime<Utc>,
    /// When the server recorded it.
    pub recorded_at: DateTime<Utc>,
    /// Sequence of the operation that recorded it.
    pub sequence: i64,
    /// Position within that operation.
    pub ordinal: i64,
}

/// One recorded Card association.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecordedAssociation {
    /// The association.
    pub row: AssociationRow,
    /// When the server recorded it.
    pub recorded_at: DateTime<Utc>,
    /// Sequence of the operation that recorded it.
    pub sequence: i64,
    /// Position within that operation.
    pub ordinal: i64,
}

/// What a read currently sees of one Run's parameters and latest metrics.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct RunHistory {
    /// Fixed parameters by name.
    pub parameters: BTreeMap<String, ParameterValue>,
    /// The latest observation of each metric series, by name then context.
    pub latest: Vec<RecordedMetric>,
}

/// One completed stored file of a Run's current Artifact output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoredFile {
    /// Run-relative path: the output path for a single-file Artifact whose
    /// one file is the output path's last segment, else the output path,
    /// `/`, then the file's path inside the Artifact.
    pub path: String,
    /// Logical output path the Artifact is bound at.
    pub output_path: String,
    /// The Artifact Card version holding the file.
    pub card_uid: String,
    /// The file's path inside the Artifact.
    pub relative_path: String,
    /// Stored byte length.
    pub size_bytes: i64,
    /// Stored content type, when known.
    pub content_type: Option<String>,
    /// Lowercase hex SHA-256 of the stored bytes.
    pub sha256: String,
    /// When storage recorded the completed object.
    pub recorded_at: DateTime<Utc>,
}

/// One page of a Run's stored files: which Artifacts are bound where, the
/// listing's filters, and where the previous page ended.
#[derive(Debug, Clone, Copy)]
pub(super) struct FilePage<'a> {
    /// `(card_uid, output_path)` of each current Artifact output.
    pub bound: &'a [(&'a str, &'a str)],
    /// Lowercase substring every listed path contains; empty for any.
    pub search: &'a str,
    /// Prefix every listed path starts with; empty for any.
    pub prefix: &'a str,
    /// Prefix every listed file's content type starts with; empty for any.
    pub content_type: &'a str,
    /// `(path, output_path)` of the previous page's last file.
    pub after: Option<(&'a str, &'a str)>,
    /// Most files returned.
    pub limit: usize,
}

/// The rows of the tracking tables one read is about.
#[derive(Debug, Clone, Copy)]
pub(super) enum Scope<'a> {
    /// The rows of these Runs.
    Runs(&'a [Uuid]),
    /// The rows of one exact Experiment version.
    Experiment(&'a str),
    /// Every row of the tenant.
    Tenant,
}

impl Scope<'_> {
    /// This scope with its values bound once in `binds`, so every table
    /// of one statement selects the same rows by the same placeholders.
    fn bind(self, binds: &mut Binds) -> BoundScope {
        match self {
            Self::Runs(runs) => {
                let list: Vec<String> = runs
                    .iter()
                    .map(|run| binds.text(&run.to_string()))
                    .collect();
                BoundScope(Some((RUN_ID, list.join(", "))))
            }
            Self::Experiment(uid) => BoundScope(Some((EXPERIMENT_CARD_UID, binds.text(uid)))),
            Self::Tenant => BoundScope(None),
        }
    }
}

/// A [`Scope`] whose values are bound: the column it selects on and the
/// placeholders of the values selected, or no condition for the tenant.
#[derive(Debug, Clone)]
struct BoundScope(Option<(&'static str, String)>);

impl BoundScope {
    /// The predicate selecting this scope's rows of the table aliased
    /// `table`.
    fn on(&self, table: &str) -> String {
        match &self.0 {
            Some((column, values)) => format!("{table}.{column} IN ({values})"),
            None => "true".to_owned(),
        }
    }
}

/// The typed values one statement binds, in placeholder order: the value
/// at index `i` replaces `$(i + 1)`, so a recorded or requested value is
/// always data and never SQL text.
#[derive(Debug, Default)]
pub(super) struct Binds(Vec<QueryParam>);

impl Binds {
    /// The placeholder of `value`, bound next.
    fn bind(&mut self, value: QueryParam) -> String {
        self.0.push(value);
        format!("${}", self.0.len())
    }

    /// The placeholder of the text `value`, bound next.
    fn text(&mut self, value: &str) -> String {
        self.bind(QueryParam::String(value.to_owned()))
    }
}

/// A half-open interval of instants: from inclusive, before exclusive;
/// either side absent leaves that side open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Interval {
    /// Earliest instant inside, inclusive.
    pub from: Option<DateTime<Utc>>,
    /// Instant every one inside precedes, exclusive.
    pub before: Option<DateTime<Utc>>,
}

impl Interval {
    /// The predicates holding `column` inside the interval, compared at the
    /// column's own microsecond precision so the bound reaches the source
    /// column; none for an open interval.
    fn on(self, column: &str, binds: &mut Binds) -> Vec<String> {
        let mut instant = |at: DateTime<Utc>| {
            format!(
                "to_timestamp_micros({})",
                binds.bind(QueryParam::Int(at.timestamp_micros()))
            )
        };
        let mut predicates = Vec::new();
        if let Some(from) = self.from {
            predicates.push(format!("{column} >= {}", instant(from)));
        }
        if let Some(before) = self.before {
            predicates.push(format!("{column} < {}", instant(before)));
        }
        predicates
    }
}

/// One Run's sorted value in a search: an instant as its exact
/// microseconds, or a metric value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(super) enum SortKey {
    /// A start or end time, as UTC microseconds.
    Micros(i64),
    /// A metric's latest value.
    Value(f64),
}

impl SortKey {
    /// The placeholder of this key, bound in `binds` at its own type.
    fn bind(self, binds: &mut Binds) -> String {
        binds.bind(match self {
            Self::Micros(micros) => QueryParam::Int(micros),
            Self::Value(value) => QueryParam::Float(value),
        })
    }
}

/// What orders a page of a metric's history, with its direction.
#[derive(Debug, Clone, Copy)]
pub(super) struct HistoryOrder {
    /// The keys, most significant first.
    pub keys: MetricHistoryOrder,
    /// Their direction.
    pub direction: SortDirection,
}

impl HistoryOrder {
    /// The key expressions of this order, most significant first; every
    /// order ends in the accepted position, which is unique.
    fn columns(self) -> &'static [&'static str] {
        match self.keys {
            MetricHistoryOrder::Recorded => &[RUN_SEQUENCE, RECORD_ORDINAL],
            MetricHistoryOrder::Step => &[
                "step",
                "CAST(observed_at AS BIGINT)",
                RUN_SEQUENCE,
                RECORD_ORDINAL,
            ],
            MetricHistoryOrder::ObservedAt => {
                &["CAST(observed_at AS BIGINT)", RUN_SEQUENCE, RECORD_ORDINAL]
            }
        }
    }

    /// The keys of `metric` under this order, in [`Self::columns`] order,
    /// padded with zeros past the order's own keys so every key of one
    /// order compares without allocating.
    pub(super) fn key(self, metric: &RecordedMetric) -> [i64; 4] {
        let observed = metric.observed_at.timestamp_micros();
        match self.keys {
            MetricHistoryOrder::Recorded => [metric.sequence, metric.ordinal, 0, 0],
            MetricHistoryOrder::Step => [metric.step, observed, metric.sequence, metric.ordinal],
            MetricHistoryOrder::ObservedAt => [observed, metric.sequence, metric.ordinal, 0],
        }
    }

    /// The predicate selecting rows strictly after `after` in this order.
    fn beyond(self, after: &[i64], binds: &mut Binds) -> String {
        let op = match self.direction {
            SortDirection::Asc => ">",
            SortDirection::Desc => "<",
        };
        let keys: Vec<(&str, String)> = self
            .columns()
            .iter()
            .zip(after)
            .map(|(column, value)| (*column, binds.bind(QueryParam::Int(*value))))
            .collect();
        keys.iter()
            .rev()
            .fold("false".to_owned(), |inner, (column, value)| {
                format!("({column} {op} {value} OR ({column} = {value} AND {inner}))")
            })
    }

    /// The ORDER BY list of this order.
    fn order_by(self) -> String {
        let direction = match self.direction {
            SortDirection::Asc => "ASC",
            SortDirection::Desc => "DESC",
        };
        self.columns()
            .iter()
            .map(|column| format!("{column} {direction}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// A condition on the latest value of a metric series.
#[derive(Debug, Clone, Copy)]
pub(super) struct SeriesPredicate<'a> {
    /// Name of the Run's metric series.
    pub name: &'a str,
    /// Comparison to apply.
    pub op: Comparison,
    /// Finite value compared against.
    pub value: f64,
}

/// An association a selected Run must have recorded.
#[derive(Debug, Clone, Copy)]
pub(super) struct AssociationFilter<'a> {
    /// The exact associated Card.
    pub card_uid: &'a str,
    /// Role the association must have.
    pub role: Option<CardRole>,
    /// Context the association must have.
    pub context: Option<&'a str>,
}

/// What a search orders Runs by.
#[derive(Debug, Clone, Copy)]
pub(super) enum OrderBy<'a> {
    /// When the Run started.
    Started,
    /// When the Run ended.
    Ended,
    /// The latest value of the Run's metric series of this name.
    Metric(&'a str),
}

/// The Runs one search page selects, every filter of which must hold.
#[derive(Debug, Clone)]
pub(super) struct Selection<'a> {
    /// The exact Experiment version searched; every Experiment when absent.
    pub experiment_uid: Option<&'a str>,
    /// Statuses selected; every status when empty.
    pub statuses: &'a [RunStatus],
    /// Parent whose children are selected.
    pub parent: Option<Uuid>,
    /// Runs selected, any of which may match; every Run when empty.
    pub run_ids: &'a [Uuid],
    /// When selected Runs started.
    pub started: Interval,
    /// When selected Runs ended; a running Run has no end and matches no
    /// bound.
    pub ended: Interval,
    /// The observations the metric predicates and metric order read.
    pub observed: Interval,
    /// Labels the latest revision must carry.
    pub labels: &'a Labels,
    /// Producing Repository and, when given, commit.
    pub source: Option<(&'a str, Option<&'a str>)>,
    /// Parameters the Run must have fixed with these values.
    pub parameters: &'a BTreeMap<String, ParameterValue>,
    /// Associations the Run must have recorded.
    pub associations: Vec<AssociationFilter<'a>>,
    /// Conditions on the Run's latest metric values.
    pub metrics: Vec<SeriesPredicate<'a>>,
    /// Whether only Runs whose recording is complete are selected.
    pub complete_only: bool,
    /// The sorted value.
    pub order_by: OrderBy<'a>,
    /// The direction of the sorted value; the Run id always ascends.
    pub direction: SortDirection,
    /// The sorted value and Run the previous page ended at.
    pub after: Option<(Option<SortKey>, Uuid)>,
    /// Most Runs selected.
    pub limit: usize,
}

/// One Run whose completeness waits on rows of one native table output.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OutputCheck {
    /// The Run.
    run: Uuid,
    /// The table identity the Run bound.
    table_uid: String,
    /// The Run's exact Experiment version.
    experiment_uid: String,
    /// The sequence the Run closed at; rows stamped later never count.
    closed_sequence: i64,
    /// Rows the terminal revision expects.
    expected: i64,
}

/// Reads tracking history for one tenant.
pub(super) struct HistoryReader {
    /// The server state output reads are authorized through.
    state: AppState,
    /// The tenant read.
    tenant: DataTenantId,
    /// The tenant's SYSTEM principal.
    system: Option<PrincipalId>,
    /// Runs each query under the tenant's SYSTEM read authority.
    query: ScheduledQueryCaller,
    /// Longest one query may run.
    budget: Duration,
    /// Whether a query of this reader ran without one of its sources.
    degraded: AtomicBool,
}

impl HistoryReader {
    /// A reader of `tenant`'s tracking tables through `state`.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the SYSTEM
    /// principal or its read authority is unavailable, and registry errors.
    pub(super) async fn open(state: &AppState, tenant: DataTenantId) -> Result<Self, WyrdError> {
        let unavailable = |error: &dyn std::fmt::Display| {
            tracing::warn!(%error, "experiment history cannot be read");
            WyrdError::from(BifrostError::QueryVisibilityUnavailable)
        };
        let mut conn = state.registry_tenant_conn(tenant).await?;
        let system = system_principal_id(&mut conn)
            .await
            .map_err(|error| unavailable(&error))?;
        conn.commit().await.map_err(|error| unavailable(&error))?;
        let mut tables = [
            RunsTable::NAME,
            ParametersTable::NAME,
            MetricsTable::NAME,
            HardwareTable::NAME,
            AssociationsTable::NAME,
        ]
        .map(|name| TableRef::new(BifrostNamespace::Experiments, name))
        .to_vec();
        // A Run's output files are the completed objects of its Artifacts.
        tables.push(TableRef::new(BifrostNamespace::Storage, ObjectsTable::NAME));
        let system = system.map(PrincipalId::new);
        let read = SystemReadAuthority::resolve(state, tenant, system, &tables)
            .await
            .map_err(|error| unavailable(&error))?;
        Ok(Self {
            state: state.clone(),
            tenant,
            system,
            query: ScheduledQueryCaller::new(
                state.clone(),
                read.into_context(),
                CancellationToken::new(),
            ),
            budget: state.settings.limits.timeout / 2,
            degraded: AtomicBool::new(false),
        })
    }

    /// Every batch `sql` returns with `binds` bound; a table the tenant
    /// never wrote reads as no rows.
    ///
    /// # Errors
    /// Returns the query's own error when it fails.
    async fn rows(&self, query: (String, Binds)) -> Result<Vec<RecordBatch>, WyrdError> {
        Ok(self.read(&self.query, query).await?.unwrap_or_default())
    }

    /// Every batch `sql` returns through `caller` with `binds` bound, or
    /// `None` when a table it reads is not visible to it.
    ///
    /// # Errors
    /// Returns the query's own error when it fails.
    async fn read(
        &self,
        caller: &ScheduledQueryCaller,
        (sql, binds): (String, Binds),
    ) -> Result<Option<Vec<RecordBatch>>, WyrdError> {
        let mut batches = Vec::new();
        let run = caller.run_with(
            BifrostQueryRequest {
                params: binds.0,
                sql,
                deadline_ms: Some(i64::try_from(self.budget.as_millis()).unwrap_or(i64::MAX)),
                profile: false,
                row_limit: None,
            },
            |batch| {
                batches.push(batch);
                Ok(())
            },
        );
        match run.await {
            Err(error) if error.code() == TABLE_NOT_FOUND => return Ok(None),
            Err(error) => return Err(error),
            Ok(outcome) if outcome.terminal.outcome == QueryTerminalOutcome::Degraded => {
                self.degraded.store(true, Ordering::Relaxed);
            }
            Ok(_) => {}
        }
        Ok(Some(batches))
    }

    /// Whether a query of this reader ran without one of its sources, so
    /// what it read cannot show a recording complete or a Run absent.
    pub(super) fn degraded(&self) -> bool {
        self.degraded.load(Ordering::Relaxed)
    }

    /// Each of `runs` Bifrost shows a revision of, as recorded; a Run with
    /// no visible revision is absent.
    ///
    /// No Run is reported complete by a reader one of whose queries ran
    /// without one of its sources.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn recorded(&self, runs: &[Uuid]) -> Result<Vec<RecordedRun>, WyrdError> {
        if runs.is_empty() {
            return Ok(Vec::new());
        }
        let batches = self.rows(Self::recorded_sql(runs)).await?;
        let mut recorded = Vec::with_capacity(runs.len());
        for batch in &batches {
            for row in 0..batch.num_rows() {
                recorded.push(recorded_run(batch, row)?);
            }
        }
        let checks = output_checks(&mut recorded);
        if !checks.is_empty() {
            let tables: Vec<TableRef> = checks
                .keys()
                .filter_map(|table| TableRef::parse_fqn(table))
                .collect();
            let caller = ScheduledQueryCaller::new(
                self.state.clone(),
                SystemReadAuthority::resolve(&self.state, self.tenant, self.system, &tables)
                    .await
                    .map_err(|error| {
                        tracing::warn!(%error, "table outputs cannot be read");
                        WyrdError::from(BifrostError::QueryVisibilityUnavailable)
                    })?
                    .into_context(),
                CancellationToken::new(),
            );
            // One query context runs one query at a time, so the reads are
            // sequential.
            for (table, checks) in &checks {
                let registered = match TableRef::parse_fqn(table) {
                    Some(table) => SystemReadAuthority::table_uid(&self.state, self.tenant, &table)
                        .await
                        .map_err(|error| {
                            tracing::warn!(%error, "table outputs cannot be read");
                            WyrdError::from(BifrostError::QueryVisibilityUnavailable)
                        })?,
                    None => None,
                };
                let answer = self.read(&caller, output_sql(table, checks)).await?;
                settle_outputs(&mut recorded, checks, registered, answer.as_deref())?;
            }
        }
        for run in &mut recorded {
            run.complete &= !self.degraded();
        }
        Ok(recorded)
    }

    /// One page of the Runs `selection` selects, in its order: each Run's
    /// id and sorted value.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when a
    /// complete-only selection ran without one of its sources, the query
    /// error when the read fails, and an internal error when a row is
    /// malformed.
    pub(super) async fn select(
        &self,
        selection: &Selection<'_>,
    ) -> Result<Vec<(Uuid, Option<SortKey>)>, WyrdError> {
        let mut selected = self.page(selection).await?;
        if !selection.complete_only {
            return Ok(selected);
        }
        // Output rows are counted per output table outside the selecting
        // query, so the Runs they leave pending are dropped before the page
        // is cut, and selection continues until the page is full or the
        // history ends.
        let mut kept = Vec::with_capacity(selection.limit);
        let mut next = selection.clone();
        loop {
            let exhausted = selected.len() < next.limit;
            let last = selected.last().map(|(run, key)| (*key, *run));
            let ids: Vec<Uuid> = selected.iter().map(|(run, _)| *run).collect();
            let complete: Vec<Uuid> = self
                .recorded(&ids)
                .await?
                .into_iter()
                .filter_map(|run| run.complete.then_some(run.run_id))
                .collect();
            kept.extend(
                selected
                    .into_iter()
                    .filter(|(run, _)| complete.contains(run)),
            );
            if self.degraded() {
                return Err(BifrostError::QueryVisibilityUnavailable.into());
            }
            if exhausted || kept.len() >= selection.limit {
                return Ok(kept);
            }
            next.after = last;
            next.limit = selection.limit - kept.len();
            selected = self.page(&next).await?;
        }
    }

    /// One page of what `selection` selects in the selecting query alone.
    ///
    /// # Errors
    /// As [`Self::select`].
    async fn page(
        &self,
        selection: &Selection<'_>,
    ) -> Result<Vec<(Uuid, Option<SortKey>)>, WyrdError> {
        let batches = self.rows(Self::select_sql(selection)).await?;
        if selection.complete_only && self.degraded() {
            return Err(BifrostError::QueryVisibilityUnavailable.into());
        }
        let mut selected = Vec::new();
        for batch in &batches {
            let sorted = column(batch, "sort_value")?;
            for row in 0..batch.num_rows() {
                let key = if sorted.is_null(row) {
                    None
                } else if let Some(micros) = sorted.as_primitive_opt::<Int64Type>() {
                    Some(SortKey::Micros(micros.value(row)))
                } else {
                    let values = sorted
                        .as_primitive_opt::<Float64Type>()
                        .ok_or_else(|| internal("sort_value is neither a time nor a value"))?;
                    Some(SortKey::Value(values.value(row)))
                };
                selected.push((run(batch, row)?, key));
            }
        }
        Ok(selected)
    }

    /// What is currently visible of each of `runs`' parameters and latest
    /// metrics, the latest read of the observations inside `observed`; a
    /// Run with no visible row has an empty history.
    ///
    /// # Errors
    /// Returns the query error when a read fails and an internal error when
    /// a row is malformed.
    pub(super) async fn histories(
        &self,
        runs: &[Uuid],
        observed: Interval,
    ) -> Result<HashMap<Uuid, RunHistory>, WyrdError> {
        let mut histories: HashMap<Uuid, RunHistory> = runs
            .iter()
            .map(|run| (*run, RunHistory::default()))
            .collect();
        if runs.is_empty() {
            return Ok(histories);
        }
        let scope = Scope::Runs(runs);
        // One query context runs one query at a time, so the reads are
        // sequential.
        let parameters = self.rows(Self::parameters_sql(scope)).await?;
        let latest = self.rows(Self::latest_sql(scope, observed)).await?;
        for batch in &parameters {
            for row in 0..batch.num_rows() {
                let value = parameter(batch, row)?;
                if let Some(history) = histories.get_mut(&run(batch, row)?) {
                    history
                        .parameters
                        .insert(required(batch, "name", row)?, value);
                }
            }
        }
        for batch in &latest {
            for row in 0..batch.num_rows() {
                if let Some(history) = histories.get_mut(&run(batch, row)?) {
                    history.latest.push(metric(batch, row)?);
                }
            }
        }
        for history in histories.values_mut() {
            history
                .latest
                .sort_by(|left, right| left.name.cmp(&right.name));
        }
        Ok(histories)
    }

    /// The distinct names of the hardware measurements `run` recorded, in
    /// name order; never the samples themselves.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn hardware_measurements(&self, run: Uuid) -> Result<Vec<String>, WyrdError> {
        let batches = self.rows(Self::hardware_sql(run)).await?;
        let mut names = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                names.push(required(batch, "name", row)?);
            }
        }
        Ok(names)
    }

    /// Every Card association `run` recorded, in recording order.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn associations(
        &self,
        run: Uuid,
    ) -> Result<Vec<RecordedAssociation>, WyrdError> {
        let batches = self.rows(Self::associations_sql(run)).await?;
        let mut associations = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                associations.push(RecordedAssociation {
                    row: AssociationRow {
                        associated_card_uid: required(batch, "associated_card_uid", row)?,
                        card_kind: required(batch, "card_kind", row)?,
                        card_name: required(batch, "card_name", row)?,
                        card_version: required(batch, "card_version", row)?,
                        role: CardRole::parse(&required(batch, "role", row)?)
                            .ok_or_else(|| internal("an association has an unknown role"))?,
                        context: text(batch, "context", row)?,
                        path: text(batch, "logical_path", row)?,
                    },
                    recorded_at: instant(batch, WYRD_INGESTED_AT, row)?,
                    sequence: int(batch, RUN_SEQUENCE, row)?,
                    ordinal: int(batch, RECORD_ORDINAL, row)?,
                });
            }
        }
        associations.sort_by_key(|association| (association.sequence, association.ordinal));
        Ok(associations)
    }

    /// One page of the completed files of the Artifacts `page` binds, in
    /// `(path, output_path)` order.
    ///
    /// A Card with a deletion lists nothing, and a file recorded complete
    /// more than once lists its latest record.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn files(&self, page: FilePage<'_>) -> Result<Vec<StoredFile>, WyrdError> {
        if page.bound.is_empty() {
            return Ok(Vec::new());
        }
        let batches = self.rows(Self::files_sql(page)).await?;
        let mut files = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                files.push(StoredFile {
                    path: required(batch, "path", row)?,
                    output_path: required(batch, "output_path", row)?,
                    card_uid: required(batch, SUBJECT_CARD_UID, row)?,
                    relative_path: required(batch, "relative_path", row)?,
                    size_bytes: int(batch, "size_bytes", row)?,
                    content_type: text(batch, "content_type", row)?,
                    sha256: required(batch, "sha256", row)?,
                    recorded_at: instant(batch, "recorded_at", row)?,
                });
            }
        }
        files.sort_by(|left, right| {
            (&left.path, &left.output_path).cmp(&(&right.path, &right.output_path))
        });
        Ok(files)
    }

    /// The query for one [`FilePage`]: the bound Cards' object rows,
    /// selected at the source by Card, folded to one latest completed row
    /// per file of each undeleted Card, named by Run path, then filtered and
    /// paged.
    fn files_sql(page: FilePage<'_>) -> (String, Binds) {
        let mut binds = Binds::default();
        let mut cards = Vec::new();
        let mut rows = Vec::new();
        for (card, output) in page.bound {
            let card = binds.text(card);
            rows.push(format!("({card}, {})", binds.text(output)));
            cards.push(card);
        }
        let mut conditions = vec!["true".to_owned()];
        if !page.search.is_empty() {
            conditions.push(format!(
                "strpos(lower(path), {}) > 0",
                binds.text(page.search)
            ));
        }
        if !page.prefix.is_empty() {
            conditions.push(format!("starts_with(path, {})", binds.text(page.prefix)));
        }
        if !page.content_type.is_empty() {
            conditions.push(format!(
                "starts_with(content_type, {})",
                binds.text(page.content_type)
            ));
        }
        if let Some((path, output)) = page.after {
            let (path, output) = (binds.text(path), binds.text(output));
            conditions.push(format!(
                "(path > {path} OR (path = {path} AND output_path > {output}))"
            ));
        }
        let sql = format!(
            "WITH bound (card, output_path) AS (VALUES {rows}), \
             objects AS (SELECT {SUBJECT_CARD_UID}, relative_path, sha256, size_bytes, \
                                content_type, origin, state, recorded_at \
                           FROM bifrost.storage.objects \
                          WHERE {SUBJECT_CARD_UID} IN ({cards})), \
             live AS (SELECT *, count(*) OVER (PARTITION BY {SUBJECT_CARD_UID}) AS files \
                        FROM (SELECT objects.*, row_number() OVER (\
                                     PARTITION BY {SUBJECT_CARD_UID}, relative_path \
                                     ORDER BY recorded_at DESC) AS pick \
                                FROM objects \
                               WHERE origin = '{file}' AND state = '{completed}' \
                                 AND {SUBJECT_CARD_UID} NOT IN (\
                                     SELECT {SUBJECT_CARD_UID} FROM objects \
                                      WHERE state = '{deleted}')) \
                       WHERE pick = 1), \
             named AS (SELECT CASE WHEN live.files = 1 AND live.relative_path = \
                                        regexp_replace(bound.output_path, '^.*/', '') \
                                   THEN bound.output_path \
                                   ELSE concat(bound.output_path, '/', live.relative_path) \
                              END AS path, \
                              bound.output_path, live.{SUBJECT_CARD_UID}, live.relative_path, \
                              live.sha256, live.size_bytes, live.content_type, live.recorded_at \
                         FROM bound JOIN live ON live.{SUBJECT_CARD_UID} = bound.card) \
             SELECT * FROM named WHERE {conditions} \
             ORDER BY path, output_path LIMIT {limit}",
            rows = rows.join(", "),
            cards = cards.join(", "),
            file = ObjectOrigin::CardFile.as_str(),
            completed = ObjectState::Completed.as_str(),
            deleted = ObjectState::Deleted.as_str(),
            conditions = conditions.join(" AND "),
            limit = page.limit,
        );
        (sql, binds)
    }

    /// The query for every parameter the Runs in `scope` fixed, with its
    /// typed value.
    fn parameters_sql(scope: Scope<'_>) -> (String, Binds) {
        let mut binds = Binds::default();
        let sql = format!(
            "SELECT {RUN_ID}, name, value_type, value_int, value_float, value_string, \
                    value_bool, value_json \
               FROM bifrost.experiments.parameters AS history WHERE {}",
            scope.bind(&mut binds).on("history")
        );
        (sql, binds)
    }

    /// The query for the distinct names of the hardware measurements `run`
    /// recorded, in name order.
    fn hardware_sql(run: Uuid) -> (String, Binds) {
        let mut binds = Binds::default();
        let sql = format!(
            "SELECT DISTINCT name FROM bifrost.experiments.hardware AS history \
             WHERE {} ORDER BY name",
            Scope::Runs(&[run]).bind(&mut binds).on("history")
        );
        (sql, binds)
    }

    /// The query for every Card association `run` recorded, with its
    /// recorded position and time.
    fn associations_sql(run: Uuid) -> (String, Binds) {
        let mut binds = Binds::default();
        let sql = format!(
            "SELECT associated_card_uid, card_kind, card_name, card_version, role, context, \
                    logical_path, {RUN_SEQUENCE}, {RECORD_ORDINAL}, {WYRD_INGESTED_AT} \
             FROM bifrost.experiments.associations AS history WHERE {}",
            Scope::Runs(&[run]).bind(&mut binds).on("history")
        );
        (sql, binds)
    }

    /// The `latest` projection: the highest-sequence revision of each Run
    /// in `scope`, which is the Run as recorded.
    fn latest_cte(scope: &BoundScope) -> String {
        format!(
            "latest AS (SELECT * FROM (SELECT revision.*, row_number() OVER (\
                 PARTITION BY revision.{RUN_ID} ORDER BY revision.{RUN_SEQUENCE} DESC) \
                 AS revision_position \
               FROM bifrost.experiments.runs AS revision WHERE {}) AS revisions \
             WHERE revision_position = 1)",
            scope.on("revision")
        )
    }

    /// The `complete` projection over `latest`: the Runs in `scope` whose
    /// whole recording is visible.
    ///
    /// A Run is complete only when its latest revision is terminal, names
    /// the sequence it closed at, and the distinct parameter names and the
    /// metric, hardware and association rows visible for that exact
    /// Experiment and Run through its closed sequence equal the four totals
    /// the revision expects. A missing total, a missing
    /// row, or a row recorded after the closed sequence leaves it pending.
    fn complete_cte(scope: &BoundScope) -> String {
        let counted = |name: &str, table: &str, count: &str| {
            format!(
                "{name} AS (SELECT history.{RUN_ID}, {count} AS seen \
                   FROM bifrost.experiments.{table} AS history \
                   JOIN latest ON latest.{RUN_ID} = history.{RUN_ID} \
                    AND latest.{EXPERIMENT_CARD_UID} = history.{EXPERIMENT_CARD_UID} \
                  WHERE {} AND history.{RUN_SEQUENCE} <= latest.closed_sequence \
                  GROUP BY history.{RUN_ID})",
                scope.on("history")
            )
        };
        format!(
            "{}, {}, {}, {}, complete AS (SELECT latest.{RUN_ID} FROM latest \
               LEFT JOIN parameter_counts ON parameter_counts.{RUN_ID} = latest.{RUN_ID} \
               LEFT JOIN metric_counts ON metric_counts.{RUN_ID} = latest.{RUN_ID} \
               LEFT JOIN hardware_counts ON hardware_counts.{RUN_ID} = latest.{RUN_ID} \
               LEFT JOIN association_counts ON association_counts.{RUN_ID} = latest.{RUN_ID} \
              WHERE latest.status <> 'running' \
                AND latest.closed_sequence IS NOT NULL \
                AND coalesce(parameter_counts.seen, 0) = latest.expected_parameter_count \
                AND coalesce(metric_counts.seen, 0) = latest.expected_metric_rows \
                AND coalesce(hardware_counts.seen, 0) = latest.expected_hardware_rows \
                AND coalesce(association_counts.seen, 0) = latest.expected_association_rows)",
            counted(
                "parameter_counts",
                ParametersTable::NAME,
                "count(DISTINCT history.name)"
            ),
            counted("metric_counts", MetricsTable::NAME, "count(*)"),
            counted("hardware_counts", HardwareTable::NAME, "count(*)"),
            counted("association_counts", AssociationsTable::NAME, "count(*)"),
        )
    }

    /// The order whose first observation of a series is its latest: the
    /// largest step, then the latest observation time, then the last
    /// recorded position.
    const LATEST_FIRST: &'static str = "observation.step DESC, observation.observed_at DESC, \
         observation.run_sequence DESC, observation.record_ordinal DESC";

    /// The predicates selecting the observations of the Runs in `scope`
    /// observed inside `observed`, of `names` when given.
    fn observations_in(
        scope: &BoundScope,
        observed: Interval,
        names: Option<&[&str]>,
        binds: &mut Binds,
    ) -> Vec<String> {
        let mut filters = vec![scope.on("observation")];
        filters.extend(observed.on("observation.observed_at", binds));
        if let Some(names) = names {
            let names: Vec<String> = names.iter().map(|name| binds.text(name)).collect();
            filters.push(format!("observation.name IN ({})", names.join(", ")));
        }
        filters
    }

    /// The `series` projection of a search: the latest value of each of the
    /// metric series `names` of the Runs in `scope`, observed inside
    /// `observed`.
    ///
    /// A series is one Run's metric name, aggregated to the value of its
    /// [latest](Self::LATEST_FIRST) observation, so a search reads the series
    /// it compares or sorts and never the rest of the history. The Run-start
    /// interval `started` also bounds the observations read: each carries its
    /// Run's start, so the bound selects exactly the Runs the search can
    /// match. Selected Run ids need no copy here: the optimizer carries the
    /// search's Run predicate into this scan through the join on the Run.
    fn series_cte(
        scope: &BoundScope,
        (observed, started): (Interval, Interval),
        names: &[&str],
        binds: &mut Binds,
    ) -> String {
        let mut filters = Self::observations_in(scope, observed, Some(names), binds);
        filters.extend(started.on(&format!("observation.{RUN_STARTED_AT}"), binds));
        format!(
            "series AS (SELECT observation.{RUN_ID} AS {RUN_ID}, observation.name AS name, \
                    first_value(observation.value ORDER BY {}) AS value \
               FROM bifrost.experiments.metrics AS observation WHERE {} \
               GROUP BY observation.{RUN_ID}, observation.name)",
            Self::LATEST_FIRST,
            filters.join(" AND ")
        )
    }

    /// The query for the latest observation inside `observed` of every
    /// metric series of the Runs in `scope`: each series aggregated to the
    /// one [latest](Self::LATEST_FIRST) observation, every field of which is
    /// that observation's.
    fn latest_sql(scope: Scope<'_>, observed: Interval) -> (String, Binds) {
        let mut binds = Binds::default();
        let scope = scope.bind(&mut binds);
        let filters = Self::observations_in(&scope, observed, None, &mut binds);
        let sql = format!(
            "SELECT {RUN_ID}, name, latest['value'] AS value, latest['step'] AS step, \
                    latest['observed_at'] AS observed_at, \
                    latest['{WYRD_INGESTED_AT}'] AS {WYRD_INGESTED_AT}, \
                    latest['{RUN_SEQUENCE}'] AS {RUN_SEQUENCE}, \
                    latest['{RECORD_ORDINAL}'] AS {RECORD_ORDINAL} \
               FROM (SELECT observation.{RUN_ID} AS {RUN_ID}, observation.name AS name, \
                            first_value(named_struct('value', observation.value, \
                                'step', observation.step, \
                                'observed_at', observation.observed_at, \
                                '{WYRD_INGESTED_AT}', observation.{WYRD_INGESTED_AT}, \
                                '{RUN_SEQUENCE}', observation.{RUN_SEQUENCE}, \
                                '{RECORD_ORDINAL}', observation.{RECORD_ORDINAL}) \
                                ORDER BY {}) AS latest \
                       FROM bifrost.experiments.metrics AS observation WHERE {} \
                      GROUP BY observation.{RUN_ID}, observation.name) AS series",
            Self::LATEST_FIRST,
            filters.join(" AND ")
        );
        (sql, binds)
    }

    /// The query for each of `runs` as recorded: its latest revision and
    /// whether its recording is complete.
    fn recorded_sql(runs: &[Uuid]) -> (String, Binds) {
        let mut binds = Binds::default();
        let scope = Scope::Runs(runs).bind(&mut binds);
        let sql = format!(
            "WITH {}, {} SELECT latest.{RUN_ID}, latest.{EXPERIMENT_CARD_UID}, \
                    experiment_name, experiment_version, run_name, parent_run_id, status, \
                    started_at, ended_at, closed_sequence, expected_parameter_count, \
                    expected_metric_rows, expected_hardware_rows, expected_association_rows, \
                    description, labels, source_repository_uid, source_repository_name, \
                    source_repository_version, source_commit, source_uri, source_dirty, \
                    hardware_enabled, hardware_limitations, table_outputs, \
                    complete.{RUN_ID} IS NOT NULL AS recording_complete \
               FROM latest LEFT JOIN complete ON complete.{RUN_ID} = latest.{RUN_ID}",
            Self::latest_cte(&scope),
            Self::complete_cte(&scope),
        );
        (sql, binds)
    }

    /// The query for one page of the Runs `selection` selects: each Run's
    /// id and sorted value, in the search order.
    ///
    /// Every filter, the complete-only exclusion and the continuation apply
    /// before the order and the limit, so the limit bounds the page and
    /// never the history searched. A Run without the sorted value follows
    /// every Run that has one in either direction, and the Run id breaks
    /// every tie. A time is ordered as its exact microseconds.
    fn select_sql(selection: &Selection<'_>) -> (String, Binds) {
        let mut binds = Binds::default();
        let scope = selection
            .experiment_uid
            .map_or(Scope::Tenant, Scope::Experiment)
            .bind(&mut binds);
        let mut projections = vec![Self::latest_cte(&scope)];
        if selection.complete_only {
            projections.push(Self::complete_cte(&scope));
        }
        let mut series: Vec<&str> = selection.metrics.iter().map(|metric| metric.name).collect();
        if let OrderBy::Metric(name) = selection.order_by {
            series.push(name);
        }
        if !series.is_empty() {
            series.sort_unstable();
            series.dedup();
            projections.push(Self::series_cte(
                &scope,
                (selection.observed, selection.started),
                &series,
                &mut binds,
            ));
        }
        let micros = |column: &str| format!("CAST(latest.{column} AS BIGINT)");
        let (sorted, join) = match selection.order_by {
            OrderBy::Started => (micros("started_at"), ""),
            OrderBy::Ended => (micros("ended_at"), ""),
            OrderBy::Metric(name) => {
                projections.push(format!(
                    "sorted AS (SELECT {RUN_ID}, value FROM series WHERE name = {})",
                    binds.text(name)
                ));
                (
                    "sorted.value".to_owned(),
                    " LEFT JOIN sorted ON sorted.run_id = latest.run_id",
                )
            }
        };

        let mut filters = vec!["true".to_owned()];
        filters.extend(selection.started.on("latest.started_at", &mut binds));
        filters.extend(selection.ended.on("latest.ended_at", &mut binds));
        if !selection.run_ids.is_empty() {
            filters.push(Scope::Runs(selection.run_ids).bind(&mut binds).on("latest"));
        }
        if !selection.statuses.is_empty() {
            let statuses: Vec<String> = selection
                .statuses
                .iter()
                .map(|status| binds.text(status.as_str()))
                .collect();
            filters.push(format!("latest.status IN ({})", statuses.join(", ")));
        }
        if let Some(parent) = selection.parent {
            filters.push(format!(
                "latest.parent_run_id = {}",
                binds.text(&parent.to_string())
            ));
        }
        for (key, value) in selection.labels {
            filters.push(format!(
                "latest.labels ->> {} = {}",
                binds.text(key.as_str()),
                binds.text(value.as_str())
            ));
        }
        if let Some((repository, commit)) = selection.source {
            filters.push(format!(
                "latest.source_repository_uid = {}",
                binds.text(repository)
            ));
            if let Some(commit) = commit {
                filters.push(format!("latest.source_commit = {}", binds.text(commit)));
            }
        }
        let recorded = |table: &str, filter: String| {
            format!(
                "latest.{RUN_ID} IN (SELECT history.{RUN_ID} \
                   FROM bifrost.experiments.{table} AS history WHERE {} AND {filter})",
                scope.on("history")
            )
        };
        for (name, value) in selection.parameters {
            let filter = format!(
                "history.name = {} AND {}",
                binds.text(name),
                Self::parameter_is("history", value, &mut binds)
            );
            filters.push(recorded(ParametersTable::NAME, filter));
        }
        for association in &selection.associations {
            let mut filter = format!(
                "history.associated_card_uid = {}",
                binds.text(association.card_uid)
            );
            if let Some(role) = association.role {
                filter = format!("{filter} AND history.role = {}", binds.text(role.as_str()));
            }
            if let Some(context) = association.context {
                filter = format!("{filter} AND history.context = {}", binds.text(context));
            }
            filters.push(recorded(AssociationsTable::NAME, filter));
        }
        for predicate in &selection.metrics {
            let op = match predicate.op {
                Comparison::Eq => "=",
                Comparison::Ne => "<>",
                Comparison::Lt => "<",
                Comparison::Le => "<=",
                Comparison::Gt => ">",
                Comparison::Ge => ">=",
            };
            filters.push(format!(
                "latest.{RUN_ID} IN (SELECT {RUN_ID} FROM series WHERE name = {} \
                   AND value {op} {})",
                binds.text(predicate.name),
                binds.bind(QueryParam::Float(predicate.value))
            ));
        }
        if selection.complete_only {
            filters.push(format!(
                "latest.{RUN_ID} IN (SELECT {RUN_ID} FROM complete)"
            ));
        }

        let (direction, beyond) = match selection.direction {
            SortDirection::Asc => ("ASC", ">"),
            SortDirection::Desc => ("DESC", "<"),
        };
        let continued = match selection.after {
            None => "true".to_owned(),
            Some((None, run)) => {
                format!(
                    "sort_value IS NULL AND {RUN_ID} > {}",
                    binds.text(&run.to_string())
                )
            }
            Some((Some(value), run)) => {
                let value = value.bind(&mut binds);
                format!(
                    "(sort_value {beyond} {value} OR (sort_value = {value} AND {RUN_ID} > {}) \
                      OR sort_value IS NULL)",
                    binds.text(&run.to_string())
                )
            }
        };
        let sql = format!(
            "WITH {} SELECT {RUN_ID}, sort_value FROM (\
                 SELECT latest.{RUN_ID} AS {RUN_ID}, {sorted} AS sort_value \
                   FROM latest{join} WHERE {}) AS matched \
              WHERE {continued} \
              ORDER BY sort_value IS NULL, sort_value {direction}, {RUN_ID} LIMIT {}",
            projections.join(", "),
            filters.join(" AND "),
            selection.limit
        );
        (sql, binds)
    }

    /// The predicate that the parameters row aliased `table` holds exactly
    /// `value`: the same type in its own slot and the same value. A
    /// structured value is compared in Bifrost's one rendering of both
    /// sides, so key order and number spelling never decide a match.
    fn parameter_is(table: &str, value: &ParameterValue, binds: &mut Binds) -> String {
        let same = match value {
            ParameterValue::Int(value) => {
                format!(
                    "{table}.value_int = {}",
                    binds.bind(QueryParam::Int(*value))
                )
            }
            ParameterValue::Float(value) => format!(
                "{table}.value_float = {}",
                binds.bind(QueryParam::Float(*value))
            ),
            ParameterValue::Str(value) => {
                format!("{table}.value_string = {}", binds.text(value))
            }
            ParameterValue::Bool(value) => format!(
                "{table}.value_bool = {}",
                binds.bind(QueryParam::Bool(*value))
            ),
            ParameterValue::Json(value) => format!(
                "to_json({table}.value_json) = to_json(parse_json({}))",
                binds.text(&value.to_string())
            ),
        };
        format!("{table}.value_type = '{}' AND {same}", value.type_name())
    }

    /// The query for up to `limit` observations of `run`'s metric `name`
    /// inside `observed`, in `order`, strictly after the keys `after`.
    fn metric_history_sql(
        run: Uuid,
        name: &str,
        observed: Interval,
        order: HistoryOrder,
        after: Option<&[i64]>,
        limit: usize,
    ) -> (String, Binds) {
        let mut binds = Binds::default();
        let mut filters = vec![
            format!("{RUN_ID} = {}", binds.text(&run.to_string())),
            format!("name = {}", binds.text(name)),
        ];
        filters.extend(observed.on("observed_at", &mut binds));
        if let Some(after) = after {
            filters.push(order.beyond(after, &mut binds));
        }
        let sql = format!(
            "SELECT {} FROM bifrost.experiments.metrics WHERE {} ORDER BY {} LIMIT {limit}",
            Self::METRIC_COLUMNS,
            filters.join(" AND "),
            order.order_by()
        );
        (sql, binds)
    }

    /// Columns of one metric observation, in [`metric`] order.
    const METRIC_COLUMNS: &'static str = "run_id, name, value, step, observed_at, \
         wyrd_ingested_at, run_sequence, record_ordinal";

    /// Up to `limit` observations of `run`'s metric `name` inside
    /// `observed`, in `order`, strictly after the keys `after`.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn metric_history(
        &self,
        run: Uuid,
        name: &str,
        (observed, order): (Interval, HistoryOrder),
        after: Option<&[i64]>,
        limit: usize,
    ) -> Result<Vec<RecordedMetric>, WyrdError> {
        let batches = self
            .rows(Self::metric_history_sql(
                run, name, observed, order, after, limit,
            ))
            .await?;
        let mut points = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                points.push(metric(batch, row)?);
            }
        }
        points.sort_by_key(|point| order.key(point));
        if order.direction == SortDirection::Desc {
            points.reverse();
        }
        Ok(points)
    }
}

/// Column `name` of `batch`.
///
/// # Errors
/// Returns an internal error when the column is absent.
fn column<'b>(batch: &'b RecordBatch, name: &str) -> Result<&'b ArrayRef, WyrdError> {
    batch
        .column_by_name(name)
        .ok_or_else(|| internal(format!("column {name} is missing")))
}

/// Text cell `row` of column `name`, `None` when null.
///
/// # Errors
/// Returns an internal error when the column is absent or not text.
fn text(batch: &RecordBatch, name: &str, row: usize) -> Result<Option<String>, WyrdError> {
    let column = column(batch, name)?;
    if column.is_null(row) {
        return Ok(None);
    }
    arrow::util::display::array_value_to_string(column, row)
        .map(Some)
        .map_err(internal)
}

/// Text cell `row` of column `name`.
///
/// # Errors
/// Returns an internal error when the cell is null or not text.
fn required(batch: &RecordBatch, name: &str, row: usize) -> Result<String, WyrdError> {
    text(batch, name, row)?.ok_or_else(|| internal(format!("{name} is null")))
}

/// Integer cell `row` of column `name`, `None` when null.
///
/// # Errors
/// Returns an internal error when the column is not 64-bit integers.
fn optional_int(batch: &RecordBatch, name: &str, row: usize) -> Result<Option<i64>, WyrdError> {
    let values = column(batch, name)?
        .as_primitive_opt::<Int64Type>()
        .ok_or_else(|| internal(format!("{name} is not an integer")))?;
    Ok((!values.is_null(row)).then(|| values.value(row)))
}

/// Integer cell `row` of column `name`.
///
/// # Errors
/// Returns an internal error when the cell is null or not a 64-bit integer.
fn int(batch: &RecordBatch, name: &str, row: usize) -> Result<i64, WyrdError> {
    optional_int(batch, name, row)?.ok_or_else(|| internal(format!("{name} is null")))
}

/// Boolean cell `row` of column `name`, `None` when null.
///
/// # Errors
/// Returns an internal error when the column is not boolean.
fn flag(batch: &RecordBatch, name: &str, row: usize) -> Result<Option<bool>, WyrdError> {
    let values = column(batch, name)?
        .as_boolean_opt()
        .ok_or_else(|| internal(format!("{name} is not a boolean")))?;
    Ok((!values.is_null(row)).then(|| values.value(row)))
}

/// Timestamp cell `row` of column `name`, `None` when null.
///
/// # Errors
/// Returns an internal error when the column is not microsecond timestamps.
fn optional_instant(
    batch: &RecordBatch,
    name: &str,
    row: usize,
) -> Result<Option<DateTime<Utc>>, WyrdError> {
    let values = column(batch, name)?
        .as_primitive_opt::<TimestampMicrosecondType>()
        .ok_or_else(|| internal(format!("{name} is not a timestamp")))?;
    if values.is_null(row) {
        return Ok(None);
    }
    DateTime::from_timestamp_micros(values.value(row))
        .map(Some)
        .ok_or_else(|| internal(format!("{name} is out of range")))
}

/// Timestamp cell `row` of column `name`.
///
/// # Errors
/// Returns an internal error when the cell is null or not a microsecond
/// timestamp.
fn instant(batch: &RecordBatch, name: &str, row: usize) -> Result<DateTime<Utc>, WyrdError> {
    optional_instant(batch, name, row)?.ok_or_else(|| internal(format!("{name} is null")))
}

/// The recorded Run of row `row` of a [`HistoryReader::recorded_sql`] batch.
///
/// A revision carries its completion only when the closed sequence and all
/// three expected totals are present.
///
/// # Errors
/// Returns an internal error when a cell is malformed.
fn recorded_run(batch: &RecordBatch, row: usize) -> Result<RecordedRun, WyrdError> {
    let total = |name: &str| optional_int(batch, name, row);
    let completion = match (
        total("closed_sequence")?,
        total("expected_parameter_count")?,
        total("expected_metric_rows")?,
        total("expected_hardware_rows")?,
        total("expected_association_rows")?,
    ) {
        (
            Some(closed_sequence),
            Some(parameters),
            Some(metric_rows),
            Some(hardware_rows),
            Some(association_rows),
        ) => Some(Completion {
            closed_sequence,
            parameters,
            metric_rows,
            hardware_rows,
            association_rows,
        }),
        _ => None,
    };
    let labels = variant_cell_to_json(column(batch, "labels")?.as_ref(), row)
        .map_err(|error| internal(format!("{error:?}")))?;
    let limitations = column(batch, "hardware_limitations")?
        .as_list_opt::<i32>()
        .ok_or_else(|| internal("hardware limitations are not a list"))?;
    let mut hardware_limitations = Vec::new();
    if !limitations.is_null(row) {
        let items = limitations.value(row);
        let items = items
            .as_struct_opt()
            .ok_or_else(|| internal("a hardware limitation is not a struct"))?;
        let items = RecordBatch::from(items);
        for item in 0..items.num_rows() {
            hardware_limitations.push(HardwareLimitation {
                producer_id: text(&items, "producer_id", item)?,
                measurement: required(&items, "measurement", item)?,
                reason: required(&items, "reason", item)?,
                observed_at: instant(&items, "observed_at", item)?,
            });
        }
    }
    let outputs = column(batch, "table_outputs")?
        .as_list_opt::<i32>()
        .ok_or_else(|| internal("table outputs are not a list"))?;
    let mut table_outputs = Vec::new();
    if !outputs.is_null(row) {
        let items = outputs.value(row);
        let items = items
            .as_struct_opt()
            .ok_or_else(|| internal("a table output is not a struct"))?;
        let items = RecordBatch::from(items);
        for item in 0..items.num_rows() {
            table_outputs.push(RunTableOutput {
                name: required(&items, "name", item)?,
                table_uid: required(&items, "table_uid", item)?,
                table_name: required(&items, "table_name", item)?,
                expected_rows: optional_int(&items, "expected_rows", item)?,
            });
        }
    }
    Ok(RecordedRun {
        run_id: run(batch, row)?,
        experiment_uid: required(batch, EXPERIMENT_CARD_UID, row)?,
        revision: Revision {
            experiment_name: required(batch, "experiment_name", row)?,
            experiment_version: required(batch, "experiment_version", row)?,
            run_name: text(batch, "run_name", row)?,
            parent_run_id: text(batch, "parent_run_id", row)?
                .map(|parent| Uuid::parse_str(&parent).map_err(internal))
                .transpose()?,
            status: RunStatus::parse(&required(batch, "status", row)?)
                .ok_or_else(|| internal("a revision has an unknown status"))?,
            started_at: instant(batch, "started_at", row)?,
            ended_at: optional_instant(batch, "ended_at", row)?,
            completion,
            description: text(batch, "description", row)?,
            labels: serde_json::from_value(labels).map_err(internal)?,
            source_repository_uid: text(batch, "source_repository_uid", row)?,
            source_repository_name: text(batch, "source_repository_name", row)?,
            source_repository_version: text(batch, "source_repository_version", row)?,
            source_commit: text(batch, "source_commit", row)?,
            source_uri: text(batch, "source_uri", row)?,
            source_dirty: flag(batch, "source_dirty", row)?,
            hardware_enabled: flag(batch, "hardware_enabled", row)?
                .ok_or_else(|| internal("hardware_enabled is null"))?,
            hardware_limitations,
            table_outputs,
        },
        complete: flag(batch, "recording_complete", row)?.unwrap_or(false),
    })
}

/// The Run row `row` of `batch` belongs to.
///
/// # Errors
/// Returns an internal error when the cell is not a Run id.
fn run(batch: &RecordBatch, row: usize) -> Result<Uuid, WyrdError> {
    Uuid::parse_str(&required(batch, RUN_ID, row)?).map_err(internal)
}

/// The parameter value of row `row` of `batch`, read from the slot its
/// `value_type` selects.
///
/// # Errors
/// Returns an internal error when the type is unknown or its slot is empty
/// or malformed.
fn parameter(batch: &RecordBatch, row: usize) -> Result<ParameterValue, WyrdError> {
    let kind = required(batch, "value_type", row)?;
    let empty = || internal(format!("a {kind} parameter has no value"));
    Ok(match kind.as_str() {
        "int" => ParameterValue::Int(optional_int(batch, "value_int", row)?.ok_or_else(empty)?),
        "float" => ParameterValue::Float(
            column(batch, "value_float")?
                .as_primitive_opt::<Float64Type>()
                .filter(|values| !values.is_null(row))
                .map(|values| values.value(row))
                .ok_or_else(empty)?,
        ),
        "str" => ParameterValue::Str(text(batch, "value_string", row)?.ok_or_else(empty)?),
        "bool" => ParameterValue::Bool(flag(batch, "value_bool", row)?.ok_or_else(empty)?),
        "json" => {
            let json = column(batch, "value_json")?;
            if json.is_null(row) {
                return Err(empty());
            }
            ParameterValue::Json(
                variant_cell_to_json(json.as_ref(), row)
                    .map_err(|error| internal(format!("{error:?}")))?,
            )
        }
        _ => return Err(internal(format!("a parameter has the unknown type {kind}"))),
    })
}

/// Metric observation `row` of `batch`.
///
/// # Errors
/// Returns an internal error when a cell is malformed.
fn metric(batch: &RecordBatch, row: usize) -> Result<RecordedMetric, WyrdError> {
    let value = column(batch, "value")?
        .as_primitive_opt::<Float64Type>()
        .filter(|values| !values.is_null(row))
        .map(|values| values.value(row))
        .ok_or_else(|| internal("value is not a float"))?;
    Ok(RecordedMetric {
        name: required(batch, "name", row)?,
        value,
        step: int(batch, "step", row)?,
        observed_at: instant(batch, "observed_at", row)?,
        recorded_at: instant(batch, WYRD_INGESTED_AT, row)?,
        sequence: int(batch, RUN_SEQUENCE, row)?,
        ordinal: int(batch, RECORD_ORDINAL, row)?,
    })
}

/// The history projections run as the query plane runs them: the rows the
/// writer stages, in the metrics table's schema, read by the reader's own SQL
/// on the query engine and decoded by the reader's own decoder.
#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;
    use datafusion::catalog::{
        CatalogProvider, MemoryCatalogProvider, MemorySchemaProvider, SchemaProvider,
    };
    use datafusion::datasource::MemTable;
    use datafusion::prelude::SessionContext;
    use datafusion::scalar::ScalarValue;

    use super::*;

    /// Second `second` of the fixture day.
    fn at(second: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + second, 0)
            .single()
            .expect("a valid instant")
    }

    /// One observation to record: metric name, value, step, and the second
    /// it was observed.
    type Sample<'a> = (&'a str, f64, i64, i64);

    /// The Experiment every fixture Run belongs to.
    const EXPERIMENT: &str = "experiment-uid";

    /// The identity the fixture catalog registered output table `name` under.
    fn registered(name: &str) -> Uuid {
        Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes())
    }

    /// The five tracking tables as Bifrost holds them: every row is staged by
    /// the production writer and gains the ingest time the catalog adds, and
    /// every read runs a production query through the production decoder.
    struct Warehouse {
        /// Rows by table name.
        tables: BTreeMap<&'static str, Vec<RecordBatch>>,
        /// Native table output rows by table name in `bifrost.datasets`.
        datasets: BTreeMap<&'static str, Vec<RecordBatch>>,
    }

    impl Warehouse {
        /// The five tables, empty.
        fn new() -> Self {
            let empty = Warehouse::operation(Uuid::nil(), 0);
            let mut warehouse = Self {
                tables: BTreeMap::new(),
                datasets: BTreeMap::new(),
            };
            let none = |_: &str| Ok(None);
            warehouse.hold(
                RunsTable::NAME,
                0,
                empty.batch::<RunsTable>(0, none).expect("rows"),
            );
            warehouse.hold(
                ParametersTable::NAME,
                0,
                empty.batch::<ParametersTable>(0, none).expect("rows"),
            );
            warehouse.hold(
                MetricsTable::NAME,
                0,
                empty.batch::<MetricsTable>(0, none).expect("rows"),
            );
            warehouse.hold(
                HardwareTable::NAME,
                0,
                empty.batch::<HardwareTable>(0, none).expect("rows"),
            );
            warehouse.hold(
                AssociationsTable::NAME,
                0,
                empty.batch::<AssociationsTable>(0, none).expect("rows"),
            );
            warehouse
        }

        /// Hold `staged` in `table`, ingested at second `second`.
        fn hold(&mut self, table: &'static str, second: i64, staged: RecordBatch) {
            let mut fields: Vec<Field> = staged
                .schema()
                .fields()
                .iter()
                .map(|field| field.as_ref().clone())
                .collect();
            let mut columns = staged.columns().to_vec();
            let ingested = instants(std::iter::repeat_n(Some(at(second)), staged.num_rows()));
            fields.push(Field::new(
                WYRD_INGESTED_AT,
                ingested.data_type().clone(),
                false,
            ));
            columns.push(ingested);
            let batch =
                RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("a held batch");
            self.tables.entry(table).or_default().push(batch);
        }

        /// Deliver `rows` rows of output table `table` for `run`, stamped
        /// with Run sequence `sequence`, as `log_table` stamps them.
        fn deliver(&mut self, table: &'static str, run: Uuid, sequence: i64, rows: usize) {
            let text = |value: &str| texts(std::iter::repeat_n(Some(value), rows));
            let batch = RecordBatch::try_from_iter([
                ("label", text("row")),
                ("experiment_card_uid", text(EXPERIMENT)),
                ("experiment_name", text("experiment")),
                ("experiment_version", text("1.0.0")),
                ("run_id", text(&run.to_string())),
                (
                    "run_sequence",
                    Arc::new(Int64Array::from(vec![sequence; rows])) as ArrayRef,
                ),
            ])
            .expect("output rows");
            self.datasets.entry(table).or_default().push(batch);
        }

        /// Operation `sequence` of Run `run`.
        fn operation(run: Uuid, sequence: i64) -> Operation<'static> {
            Operation {
                run_id: run,
                experiment_uid: EXPERIMENT,
                started_at: at(0),
                sequence,
            }
        }

        /// Record `revision` as operation `sequence` of `run`.
        fn revise(&mut self, run: Uuid, sequence: i64, revision: &Revision) {
            let staged = Self::operation(run, sequence)
                .revision(revision)
                .expect("the revision builds");
            self.hold(RunsTable::NAME, sequence, staged);
        }

        /// Record operation `sequence` of `run` fixing `parameters`.
        fn fix(&mut self, run: Uuid, sequence: i64, parameters: &[(&str, ParameterValue)]) {
            let parameters: Vec<Parameter> = parameters
                .iter()
                .map(|(name, value)| Parameter::new(*name, value.clone()).expect("a parameter"))
                .collect();
            let borrowed: Vec<&Parameter> = parameters.iter().collect();
            let staged = Self::operation(run, sequence)
                .parameters(&borrowed)
                .expect("the rows build");
            self.hold(ParametersTable::NAME, sequence, staged);
        }

        /// Record operation `sequence` of `run` observing `samples`.
        fn observe(&mut self, run: Uuid, sequence: i64, samples: &[Sample<'_>]) {
            let metrics: Vec<Metric> = samples
                .iter()
                .map(|(name, value, step, ..)| {
                    Metric::new(*name, *value)
                        .and_then(|metric| metric.with_step(*step))
                        .expect("a valid metric")
                })
                .collect();
            let rows: Vec<MetricRow<'_>> = metrics
                .iter()
                .zip(samples)
                .map(|(metric, (.., observed))| MetricRow {
                    metric,
                    observed_at: at(*observed),
                })
                .collect();
            let staged = Self::operation(run, sequence)
                .metrics(&rows)
                .expect("the rows build");
            self.hold(MetricsTable::NAME, sequence, staged);
        }

        /// Record operation `sequence` of `run` associating each
        /// `(card, role, path)`.
        fn associate(
            &mut self,
            run: Uuid,
            sequence: i64,
            cards: &[(&str, CardRole, Option<&str>)],
        ) {
            let rows: Vec<AssociationRow> = cards
                .iter()
                .map(|(card, role, path)| AssociationRow {
                    associated_card_uid: (*card).to_owned(),
                    card_kind: "Model".to_owned(),
                    card_name: (*card).to_owned(),
                    card_version: "1.0.0".to_owned(),
                    role: *role,
                    context: None,
                    path: path.map(str::to_owned),
                })
                .collect();
            let staged = Self::operation(run, sequence)
                .associations(&rows)
                .expect("the rows build");
            self.hold(AssociationsTable::NAME, sequence, staged);
        }

        /// What `sql` answers over the held tables.
        ///
        /// # Panics
        /// Panics when the SQL does not plan or run.
        async fn answer(&self, (sql, binds): &(String, Binds)) -> Vec<RecordBatch> {
            let experiments = Arc::new(MemorySchemaProvider::new());
            for (name, batches) in &self.tables {
                let table =
                    MemTable::try_new(batches[0].schema(), vec![batches.clone()]).expect("a table");
                experiments
                    .register_table((*name).to_owned(), Arc::new(table))
                    .expect("the table registers");
            }
            let datasets = Arc::new(MemorySchemaProvider::new());
            for (name, batches) in &self.datasets {
                let table =
                    MemTable::try_new(batches[0].schema(), vec![batches.clone()]).expect("a table");
                datasets
                    .register_table((*name).to_owned(), Arc::new(table))
                    .expect("the table registers");
            }
            let catalog = Arc::new(MemoryCatalogProvider::new());
            catalog
                .register_schema(MetricsTable::NAMESPACE, experiments)
                .expect("the schema registers");
            catalog
                .register_schema("datasets", datasets)
                .expect("the schema registers");
            let context = SessionContext::new();
            context.register_catalog("bifrost", catalog);
            let values: Vec<ScalarValue> = binds
                .0
                .iter()
                .map(|value| match value {
                    QueryParam::Null => ScalarValue::Null,
                    QueryParam::Bool(value) => ScalarValue::Boolean(Some(*value)),
                    QueryParam::Int(value) => ScalarValue::Int64(Some(*value)),
                    QueryParam::Float(value) => ScalarValue::Float64(Some(*value)),
                    QueryParam::String(value) => ScalarValue::Utf8(Some(value.clone())),
                })
                .collect();
            context
                .sql(sql)
                .await
                .and_then(|frame| frame.with_param_values(values))
                .expect("the query plans")
                .collect()
                .await
                .expect("the query runs")
        }

        /// The observations `sql` selects, in the order the query returned
        /// them.
        async fn observations(&self, sql: &(String, Binds)) -> Vec<RecordedMetric> {
            let mut observations = Vec::new();
            for batch in &self.answer(sql).await {
                for row in 0..batch.num_rows() {
                    observations.push(metric(batch, row).expect("an observation decodes"));
                }
            }
            observations
        }

        /// `run` as recorded, `None` when no revision of it is held.
        async fn recorded(&self, run: Uuid) -> Option<RecordedRun> {
            self.settled(&[run]).await.pop()
        }

        /// `runs` as recorded, their output rows counted as the reader
        /// counts them; an output table not held is unreadable.
        async fn settled(&self, runs: &[Uuid]) -> Vec<RecordedRun> {
            let mut recorded = Vec::new();
            if runs.is_empty() {
                return recorded;
            }
            for batch in &self.answer(&HistoryReader::recorded_sql(runs)).await {
                for row in 0..batch.num_rows() {
                    recorded.push(recorded_run(batch, row).expect("a Run decodes"));
                }
            }
            for (table, checks) in &output_checks(&mut recorded) {
                let held = table
                    .rsplit('.')
                    .next()
                    .is_some_and(|name| self.datasets.contains_key(name));
                let answer = if held {
                    Some(self.answer(&output_sql(table, checks)).await)
                } else {
                    None
                };
                let registered = table.rsplit('.').next().map(registered);
                settle_outputs(&mut recorded, checks, registered, answer.as_deref())
                    .expect("counts decode");
            }
            recorded
        }

        /// The Runs a search of the fixture Experiment selects, in order;
        /// only complete ones when `complete_only`.
        async fn selected(&self, complete_only: bool) -> Vec<Uuid> {
            self.fixing(complete_only, &BTreeMap::new()).await
        }

        /// The Runs [`Self::selected`] selects that fixed `parameters`.
        async fn fixing(
            &self,
            complete_only: bool,
            parameters: &BTreeMap<String, ParameterValue>,
        ) -> Vec<Uuid> {
            let labels = Labels::new();
            let selection = Selection {
                experiment_uid: Some(EXPERIMENT),
                statuses: &[],
                parent: None,
                run_ids: &[],
                started: Interval::default(),
                ended: Interval::default(),
                observed: Interval::default(),
                labels: &labels,
                source: None,
                parameters,
                associations: Vec::new(),
                metrics: Vec::new(),
                complete_only,
                order_by: OrderBy::Started,
                direction: SortDirection::Asc,
                after: None,
                limit: 10,
            };
            let mut selected = Vec::new();
            for batch in &self.answer(&HistoryReader::select_sql(&selection)).await {
                for row in 0..batch.num_rows() {
                    selected.push(run(batch, row).expect("a Run id decodes"));
                }
            }
            if complete_only {
                let complete: Vec<Uuid> = self
                    .settled(&selected)
                    .await
                    .into_iter()
                    .filter_map(|run| run.complete.then_some(run.run_id))
                    .collect();
                selected.retain(|run| complete.contains(run));
            }
            selected
        }
    }

    /// A Run started at second `started`: running, or finished with what
    /// `completion` says its history holds.
    fn revision(started: i64, completion: Option<Completion>) -> Revision {
        Revision {
            experiment_name: "experiment".to_owned(),
            experiment_version: "1.0.0".to_owned(),
            run_name: Some("trial".to_owned()),
            parent_run_id: None,
            status: if completion.is_some() {
                RunStatus::Finished
            } else {
                RunStatus::Running
            },
            started_at: at(started),
            ended_at: completion.map(|_| at(started + 60)),
            completion,
            description: None,
            labels: Labels::new(),
            source_repository_uid: None,
            source_repository_name: None,
            source_repository_version: None,
            source_commit: None,
            source_uri: None,
            source_dirty: None,
            hardware_enabled: false,
            hardware_limitations: Vec::new(),
            table_outputs: Vec::new(),
        }
    }

    /// A running revision expects nothing: its four totals are null, it
    /// decodes without a completion, it is pending, and a complete-only
    /// search leaves it out.
    ///
    /// # Panics
    /// Panics when a running Run carries a total or reads as complete.
    #[tokio::test]
    async fn a_running_revision_carries_no_totals_and_is_pending() {
        let run = Uuid::from_u128(1);
        let mut warehouse = Warehouse::new();
        warehouse.revise(run, 0, &revision(0, None));
        warehouse.observe(run, 1, &[("auc", 0.5, 1, 10)]);

        let recorded = warehouse.recorded(run).await.expect("the Run is recorded");

        assert_eq!(recorded.revision, revision(0, None));
        assert!(!recorded.complete);
        assert_eq!(warehouse.selected(false).await, [run]);
        assert!(warehouse.selected(true).await.is_empty());
    }

    /// A Run that ends having recorded nothing expects zero of each record,
    /// which is evidence, not absence: it reads back with its zero totals
    /// and is complete as soon as its terminal revision is visible.
    ///
    /// # Panics
    /// Panics when the zero totals are lost or the Run reads as pending.
    #[tokio::test]
    async fn a_terminal_run_that_recorded_nothing_is_complete_with_zero_totals() {
        let run = Uuid::from_u128(1);
        let ended = revision(
            0,
            Some(Completion {
                closed_sequence: 1,
                parameters: 0,
                metric_rows: 0,
                hardware_rows: 0,
                association_rows: 0,
            }),
        );
        let mut warehouse = Warehouse::new();
        warehouse.revise(run, 0, &revision(0, None));
        warehouse.revise(run, 1, &ended);

        let recorded = warehouse.recorded(run).await.expect("the Run is recorded");

        assert_eq!(recorded.revision, ended);
        assert!(recorded.complete);
        assert_eq!(warehouse.selected(true).await, [run]);
    }

    /// A finished Run is complete only once every row its terminal revision
    /// expects is visible: each fixed parameter name once however often it
    /// was restaged, every metric sample including repeated ones, and every
    /// association including a superseded output. While one record of any
    /// type is missing the Run is pending and a complete-only search leaves
    /// it out; a row recorded after the closed sequence, by another Run, or
    /// by a retry of the same parameter never stands in for it.
    ///
    /// # Panics
    /// Panics when a Run with a missing record reads as complete, or one
    /// with every record reads as pending.
    #[tokio::test]
    async fn a_recording_is_complete_only_when_every_expected_row_is_visible() {
        let (run, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let ended = revision(
            0,
            Some(Completion {
                closed_sequence: 5,
                parameters: 2,
                metric_rows: 3,
                hardware_rows: 0,
                association_rows: 2,
            }),
        );
        // What is visible first: the terminal revision and all but one row
        // of each type.
        let mut warehouse = Warehouse::new();
        warehouse.revise(run, 0, &revision(0, None));
        warehouse.revise(run, 5, &ended);
        warehouse.fix(run, 1, &[("depth", ParameterValue::Int(6))]);
        warehouse.fix(run, 2, &[("depth", ParameterValue::Int(6))]);
        warehouse.observe(run, 1, &[("auc", 0.9, 2, 20), ("auc", 0.9, 2, 20)]);
        warehouse.associate(run, 1, &[("model-a", CardRole::Output, Some("model/best"))]);
        // Rows that are not the missing ones: recorded after the Run closed,
        // or by another Run.
        warehouse.fix(run, 6, &[("late", ParameterValue::Bool(true))]);
        warehouse.observe(run, 6, &[("auc", 1.0, 3, 30)]);
        warehouse.associate(run, 6, &[("model-c", CardRole::Input, None)]);
        warehouse.fix(other, 1, &[("rate", ParameterValue::Float(0.1))]);
        warehouse.observe(other, 1, &[("auc", 0.1, 1, 10)]);
        warehouse.associate(other, 1, &[("model-b", CardRole::Input, None)]);

        // The missing rows become visible one type at a time.
        let mut seen = Vec::new();
        let state = async |warehouse: &Warehouse| {
            let recorded = warehouse.recorded(run).await.expect("the Run is recorded");
            (recorded.complete, warehouse.selected(true).await)
        };
        seen.push(state(&warehouse).await);
        warehouse.fix(run, 3, &[("rate", ParameterValue::Float(0.1))]);
        seen.push(state(&warehouse).await);
        warehouse.observe(run, 3, &[("loss", 0.2, 2, 21)]);
        seen.push(state(&warehouse).await);
        warehouse.associate(run, 4, &[("model-b", CardRole::Output, Some("model/best"))]);
        seen.push(state(&warehouse).await);

        assert_eq!(
            seen,
            [
                (false, vec![]),
                (false, vec![]),
                (false, vec![]),
                (true, vec![run]),
            ]
        );
        assert_eq!(warehouse.selected(false).await, [run]);

        // An end repeated with the same status restages the same terminal
        // revision: the Run stays one complete Run with the same totals.
        warehouse.revise(run, 5, &ended);
        let replayed = warehouse.recorded(run).await.expect("the Run is recorded");
        assert_eq!((replayed.revision, replayed.complete), (ended, true));
        assert_eq!(warehouse.selected(true).await, [run]);
    }

    /// A parameter filter selects the Runs that fixed that name with the
    /// same type and value, and every filter must hold. A Run that fixed the
    /// name with another type, even text that is no number, is no match and
    /// never fails the search.
    ///
    /// # Panics
    /// Panics when a filter selects another Run or the search fails.
    #[tokio::test]
    async fn a_parameter_filter_matches_type_and_value_across_mixed_types() {
        let values = [
            ParameterValue::Int(6),
            ParameterValue::Float(6.0),
            ParameterValue::Str("six".to_owned()),
            ParameterValue::Str("6".to_owned()),
            ParameterValue::Bool(true),
            ParameterValue::Json(serde_json::json!({"layers": [6, 3.0], "bias": true})),
        ];
        let mut warehouse = Warehouse::new();
        for (position, value) in (1_u128..).zip(&values) {
            let run = Uuid::from_u128(position);
            let second = i64::try_from(position).expect("a small position");
            warehouse.revise(run, 0, &revision(second, None));
            warehouse.fix(
                run,
                1,
                &[("depth", value.clone()), ("seed", ParameterValue::Int(1))],
            );
        }

        for (position, value) in (1_u128..).zip(&values) {
            let filter = BTreeMap::from([
                ("depth".to_owned(), value.clone()),
                ("seed".to_owned(), ParameterValue::Int(1)),
            ]);
            assert_eq!(
                warehouse.fixing(false, &filter).await,
                [Uuid::from_u128(position)],
                "{value:?}"
            );
        }
        let other = BTreeMap::from([
            ("depth".to_owned(), ParameterValue::Int(6)),
            ("seed".to_owned(), ParameterValue::Int(2)),
        ]);
        assert!(warehouse.fixing(false, &other).await.is_empty());
    }

    /// Completion evidence that is missing or impossible certifies nothing:
    /// a terminal status without its totals, one without its closed
    /// sequence, and a total no history can equal all stay pending.
    ///
    /// # Panics
    /// Panics when such a Run reads as complete.
    #[tokio::test]
    async fn missing_or_invalid_completion_evidence_stays_pending() {
        let (untotalled, unclosed, impossible) =
            (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        let mut warehouse = Warehouse::new();
        // Terminal revisions that expect nothing, one without its four
        // totals and one without its closed sequence.
        for (run, missing) in [(untotalled, "expected_"), (unclosed, "closed_sequence")] {
            let staged = Warehouse::operation(run, 1)
                .revision(&revision(
                    0,
                    Some(Completion {
                        closed_sequence: 1,
                        parameters: 0,
                        metric_rows: 0,
                        hardware_rows: 0,
                        association_rows: 0,
                    }),
                ))
                .expect("the revision builds");
            let schema = staged.schema();
            let columns = schema
                .fields()
                .iter()
                .zip(staged.columns())
                .map(|(field, column)| {
                    if field.name().starts_with(missing) {
                        new_null_array(field.data_type(), 1)
                    } else {
                        Arc::clone(column)
                    }
                })
                .collect();
            let staged = RecordBatch::try_new(schema, columns).expect("an incomplete revision");
            warehouse.hold(RunsTable::NAME, 1, staged);
        }
        warehouse.revise(
            impossible,
            1,
            &revision(
                1,
                Some(Completion {
                    closed_sequence: 1,
                    parameters: 0,
                    metric_rows: -1,
                    hardware_rows: 0,
                    association_rows: 0,
                }),
            ),
        );

        for run in [untotalled, unclosed, impossible] {
            let recorded = warehouse.recorded(run).await.expect("the Run is recorded");
            assert_eq!(recorded.revision.status, RunStatus::Finished);
            assert!(!recorded.complete, "{run} certifies nothing");
        }
        assert!(warehouse.selected(true).await.is_empty());
        let mut pending = warehouse.selected(false).await;
        pending.sort();
        assert_eq!(pending, [untotalled, unclosed, impossible]);
    }

    /// The latest observation of a Run's series of one name is its highest
    /// step, then its newest observation, then its last recorded position;
    /// another Run's rows are not read.
    ///
    /// # Panics
    /// Panics when a series' latest value is another observation's.
    #[tokio::test]
    async fn latest_is_the_highest_step_then_newest_per_series() {
        let (run, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut warehouse = Warehouse::new();
        warehouse.observe(
            run,
            1,
            &[
                ("auc", 0.5, 1, 10),
                ("auc", 0.7, 2, 11),
                ("loss", 0.3, 5, 12),
            ],
        );
        // A later operation logs a higher step, an older step again, and
        // the same step twice at one instant.
        warehouse.observe(
            run,
            2,
            &[
                ("auc", 0.9, 2, 20),
                ("auc", 0.6, 1, 21),
                ("loss", 0.2, 5, 12),
                ("loss", 0.1, 5, 12),
            ],
        );
        warehouse.observe(run, 3, &[("auc", 0.8, 2, 15)]);
        warehouse.observe(other, 9, &[("auc", 1.0, 99, 99)]);

        let mut latest: Vec<(String, f64, i64, DateTime<Utc>, i64, i64)> = warehouse
            .observations(&HistoryReader::latest_sql(
                Scope::Runs(&[run]),
                Interval::default(),
            ))
            .await
            .into_iter()
            .map(|metric| {
                (
                    metric.name,
                    metric.value,
                    metric.step,
                    metric.observed_at,
                    metric.sequence,
                    metric.ordinal,
                )
            })
            .collect();
        latest.sort_by(|left, right| left.0.cmp(&right.0));

        // Every field of a latest observation is that one observation's.
        assert_eq!(
            latest,
            [
                ("auc".to_owned(), 0.9, 2, at(20), 2, 0),
                ("loss".to_owned(), 0.1, 5, at(12), 2, 3),
            ]
        );
    }

    /// A metric's history is every sample in recording order, repeated
    /// samples included, continued after a recorded position, and bounded by
    /// the page size.
    ///
    /// # Panics
    /// Panics when a page holds other samples or another order.
    #[tokio::test]
    async fn history_pages_in_recording_order() {
        let run = Uuid::from_u128(1);
        let mut warehouse = Warehouse::new();
        warehouse.observe(run, 2, &[("auc", 0.9, 2, 20), ("auc", 0.9, 2, 20)]);
        warehouse.observe(
            run,
            1,
            &[
                ("auc", 0.5, 1, 10),
                ("loss", 0.3, 1, 10),
                ("auc", 0.7, 1, 10),
            ],
        );
        let recorded = HistoryOrder {
            keys: MetricHistoryOrder::Recorded,
            direction: SortDirection::Asc,
        };
        let page = async |after: Option<&[i64]>, limit| -> Vec<(i64, i64, f64)> {
            let sql = HistoryReader::metric_history_sql(
                run,
                "auc",
                Interval::default(),
                recorded,
                after,
                limit,
            );
            warehouse
                .observations(&sql)
                .await
                .into_iter()
                .map(|metric| (metric.sequence, metric.ordinal, metric.value))
                .collect()
        };

        assert_eq!(
            page(None, 10).await,
            [(1, 0, 0.5), (1, 2, 0.7), (2, 0, 0.9), (2, 1, 0.9)]
        );
        assert_eq!(page(None, 2).await, [(1, 0, 0.5), (1, 2, 0.7)]);
        assert_eq!(page(Some(&[1, 2]), 10).await, [(2, 0, 0.9), (2, 1, 0.9)]);
    }

    /// A history page in another order continues strictly after its last
    /// observation's keys in that order and direction: by step descending,
    /// equal steps at one instant resolve by the later accepted position
    /// first; by observation time ascending, bounds are half-open.
    ///
    /// # Panics
    /// Panics when a page skips, repeats or misorders an observation.
    #[tokio::test]
    async fn history_pages_continue_in_any_order_within_bounds() {
        let run = Uuid::from_u128(1);
        let mut warehouse = Warehouse::new();
        warehouse.observe(
            run,
            1,
            &[("auc", 0.5, 1, 0), ("auc", 0.9, 2, 60), ("auc", 0.8, 2, 60)],
        );
        let pages = async |order: HistoryOrder, observed: Interval| -> Vec<f64> {
            let mut values = Vec::new();
            let mut after: Option<[i64; 4]> = None;
            loop {
                let sql = HistoryReader::metric_history_sql(
                    run,
                    "auc",
                    observed,
                    order,
                    after.as_ref().map(|keys| &keys[..]),
                    1,
                );
                let page = warehouse.observations(&sql).await;
                let Some(last) = page.last() else {
                    break values;
                };
                after = Some(order.key(last));
                values.extend(page.iter().map(|metric| metric.value));
            }
        };
        let order = |keys, direction| HistoryOrder { keys, direction };

        assert_eq!(
            pages(
                order(MetricHistoryOrder::Step, SortDirection::Desc),
                Interval::default()
            )
            .await,
            [0.8, 0.9, 0.5]
        );
        assert_eq!(
            pages(
                order(MetricHistoryOrder::Recorded, SortDirection::Asc),
                Interval::default()
            )
            .await,
            [0.5, 0.9, 0.8]
        );
        let late = Interval {
            from: Some(at(60)),
            before: None,
        };
        assert_eq!(
            pages(
                order(MetricHistoryOrder::ObservedAt, SortDirection::Asc),
                late
            )
            .await,
            [0.9, 0.8]
        );
        let early = Interval {
            from: None,
            before: Some(at(60)),
        };
        assert_eq!(
            pages(
                order(MetricHistoryOrder::ObservedAt, SortDirection::Asc),
                early
            )
            .await,
            [0.5]
        );
    }

    /// A search reads only what it asks about: without a metric predicate
    /// or metric order it scans no metric, a metric search aggregates only
    /// the series it names, of the Runs it selects and the start cohort it
    /// bounds, to their latest value by an ordered aggregation rather than a
    /// ranking window, and no search projects the revision columns only a
    /// Run read decodes. A Run read's latest values are the same ordered
    /// aggregation.
    ///
    /// # Panics
    /// Panics when the optimized plan of a search reads a table or column
    /// it does not need.
    #[tokio::test]
    async fn a_search_scans_only_the_tables_and_series_it_reads() {
        let warehouse = Warehouse::new();
        let labels = Labels::default();
        let parameters = BTreeMap::new();
        let selection = |metrics: Vec<SeriesPredicate<'static>>, order_by| Selection {
            experiment_uid: Some(EXPERIMENT),
            statuses: &[],
            parent: None,
            run_ids: &[],
            started: Interval {
                from: Some(at(0)),
                before: None,
            },
            ended: Interval::default(),
            observed: Interval::default(),
            labels: &labels,
            source: None,
            parameters: &parameters,
            associations: Vec::new(),
            metrics,
            order_by,
            direction: SortDirection::Asc,
            complete_only: false,
            after: None,
            limit: 10,
        };
        let plan = async |selection: &Selection<'_>| {
            let (sql, binds) = HistoryReader::select_sql(selection);
            warehouse
                .answer(&(format!("EXPLAIN {sql}"), binds))
                .await
                .iter()
                .map(|batch| {
                    arrow::util::pretty::pretty_format_batches(std::slice::from_ref(batch))
                        .expect("a plan prints")
                        .to_string()
                })
                .collect::<String>()
        };

        let by_start = plan(&selection(Vec::new(), OrderBy::Started)).await;
        assert!(!by_start.contains("experiments.metrics"), "{by_start}");
        for column in ["table_outputs", "hardware_limitations", "description"] {
            assert!(!by_start.contains(column), "{column}: {by_start}");
        }

        let auc = vec![SeriesPredicate {
            name: "auc",
            op: Comparison::Gt,
            value: 0.5,
        }];
        let by_loss = plan(&selection(auc, OrderBy::Metric("loss"))).await;
        assert!(by_loss.contains("experiments.metrics"), "{by_loss}");
        assert!(
            by_loss.contains(r#"name IN ([Utf8("auc"), Utf8("loss")])"#)
                || by_loss.contains(r#"name = Utf8("auc") OR"#),
            "{by_loss}"
        );
        // The revision ranking is the only window; the series are aggregated.
        assert_eq!(
            by_loss.matches("row_number").count(),
            by_start.matches("row_number").count(),
            "{by_loss}"
        );
        assert!(
            by_loss.contains("first_value(observation.value) ORDER BY [observation.step DESC"),
            "{by_loss}"
        );
        // The metric scan is the filter naming the series; it carries the
        // start cohort.
        let series_scan = |plan: &str, needle: &str| {
            plan.lines().any(|line| {
                line.contains("FilterExec") && line.contains("name@") && line.contains(needle)
            })
        };
        assert!(series_scan(&by_loss, "run_started_at@"), "{by_loss}");

        let runs = [Uuid::from_u128(1), Uuid::from_u128(2)];
        let chosen = Selection {
            run_ids: &runs,
            ..selection(
                vec![SeriesPredicate {
                    name: "auc",
                    op: Comparison::Gt,
                    value: 0.5,
                }],
                OrderBy::Started,
            )
        };
        let by_chosen = plan(&chosen).await;
        assert!(series_scan(&by_chosen, &runs[0].to_string()), "{by_chosen}");

        let (sql, binds) = HistoryReader::latest_sql(Scope::Runs(&runs), Interval::default());
        let hydrated = warehouse
            .answer(&(format!("EXPLAIN {sql}"), binds))
            .await
            .iter()
            .map(|batch| {
                arrow::util::pretty::pretty_format_batches(std::slice::from_ref(batch))
                    .expect("a plan prints")
                    .to_string()
            })
            .collect::<String>();
        assert!(!hydrated.contains("row_number"), "{hydrated}");
        assert!(hydrated.contains("first_value(named_struct("), "{hydrated}");
    }

    /// A Run with native table outputs is complete only once every output's
    /// rows for that exact Experiment and Run through the closed sequence are
    /// visible. An empty output counts as zero, not as absent; rows of
    /// another Run or recorded after the close never stand in; and a withheld
    /// output table leaves the Run pending until it is visible again.
    ///
    /// # Panics
    /// Panics when a Run with a missing or withheld output row reads as
    /// complete, or one with every row reads as pending.
    #[tokio::test]
    async fn table_outputs_are_complete_only_when_every_output_row_is_visible() {
        let (run, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let output = |name: &str, rows: i64| RunTableOutput {
            name: name.to_owned(),
            table_uid: registered(name).simple().to_string(),
            table_name: format!("bifrost.datasets.{name}"),
            expected_rows: Some(rows),
        };
        let mut ended = revision(
            0,
            Some(Completion {
                closed_sequence: 4,
                parameters: 0,
                metric_rows: 0,
                hardware_rows: 0,
                association_rows: 0,
            }),
        );
        ended.table_outputs = vec![output("predictions", 3), output("empty", 0)];
        let mut warehouse = Warehouse::new();
        warehouse.revise(run, 0, &revision(0, None));
        warehouse.revise(run, 4, &ended);
        warehouse.deliver("predictions", run, 1, 2);
        warehouse.deliver("predictions", run, 5, 1);
        warehouse.deliver("predictions", other, 1, 1);
        warehouse.deliver("empty", other, 1, 1);

        let state = async |warehouse: &Warehouse| {
            let recorded = warehouse.recorded(run).await.expect("the Run is recorded");
            (recorded.complete, warehouse.selected(true).await)
        };
        let missing = state(&warehouse).await;
        warehouse.deliver("predictions", run, 2, 1);
        let delivered = state(&warehouse).await;
        let held = warehouse.datasets.remove("predictions").expect("held rows");
        let withheld = state(&warehouse).await;
        warehouse.datasets.insert("predictions", held);
        let restored = state(&warehouse).await;

        assert_eq!(
            [missing, delivered, withheld, restored],
            [
                (false, vec![]),
                (true, vec![run]),
                (false, vec![]),
                (true, vec![run]),
            ]
        );
        assert_eq!(
            warehouse.recorded(run).await.map(|run| run.revision),
            Some(ended),
            "the terminal snapshot keeps its output references and totals"
        );
    }

    /// A Run whose output binding names another identity than the table
    /// registered under that name is never complete, however many rows the
    /// named table holds for it; with the registered identity it is.
    ///
    /// # Panics
    /// Panics when the mismatched binding reads complete or the matching one
    /// pending.
    #[tokio::test]
    async fn an_output_bound_to_another_identity_is_never_complete() {
        let (matching, mismatched) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let ended = |table_uid: String| {
            let mut ended = revision(
                0,
                Some(Completion {
                    closed_sequence: 4,
                    parameters: 0,
                    metric_rows: 0,
                    hardware_rows: 0,
                    association_rows: 0,
                }),
            );
            ended.table_outputs = vec![RunTableOutput {
                name: "predictions".to_owned(),
                table_uid,
                table_name: "bifrost.datasets.predictions".to_owned(),
                expected_rows: Some(1),
            }];
            ended
        };
        let mut warehouse = Warehouse::new();
        warehouse.revise(
            matching,
            4,
            &ended(registered("predictions").simple().to_string()),
        );
        warehouse.revise(mismatched, 4, &ended(Uuid::now_v7().simple().to_string()));
        warehouse.deliver("predictions", matching, 1, 1);
        warehouse.deliver("predictions", mismatched, 1, 1);

        let complete: Vec<(Uuid, bool)> = warehouse
            .settled(&[matching, mismatched])
            .await
            .into_iter()
            .map(|run| (run.run_id, run.complete))
            .collect();
        assert_eq!(complete, [(matching, true), (mismatched, false)]);
    }
    /// Every read the history serves filters, bounds and projects at its
    /// source: the exact Experiment or the supplied Runs narrow the revision
    /// scan, current-state predicates wait for the latest revision, child
    /// filters are semijoins, completeness counts ignore chart bounds, and
    /// each hydration, history page and output count reads only its Runs.
    #[tokio::test]
    async fn every_read_shape_filters_and_projects_at_its_source() {
        let mut warehouse = Warehouse::new();
        warehouse.deliver("predictions", Uuid::from_u128(1), 1, 1);
        let labels: Labels = [(
            "team".parse().expect("a key"),
            "core".parse().expect("a value"),
        )]
        .into_iter()
        .collect();
        let mut parameters = BTreeMap::new();
        parameters.insert("max_depth".to_owned(), ParameterValue::Int(8));
        let runs = [Uuid::from_u128(1), Uuid::from_u128(2)];
        let statuses = [RunStatus::Finished];
        let exact = Selection {
            experiment_uid: Some(EXPERIMENT),
            statuses: &statuses,
            parent: None,
            run_ids: &[],
            started: Interval {
                from: Some(at(0)),
                before: Some(at(100)),
            },
            ended: Interval {
                from: Some(at(0)),
                before: None,
            },
            observed: Interval {
                from: Some(at(0)),
                before: Some(at(50)),
            },
            labels: &labels,
            source: None,
            parameters: &parameters,
            associations: vec![AssociationFilter {
                card_uid: "card",
                role: None,
                context: None,
            }],
            metrics: vec![SeriesPredicate {
                name: "auc",
                op: Comparison::Gt,
                value: 0.5,
            }],
            order_by: OrderBy::Metric("loss"),
            direction: SortDirection::Asc,
            complete_only: true,
            after: None,
            limit: 11,
        };
        let discovery = Selection {
            experiment_uid: None,
            run_ids: &runs,
            ..exact.clone()
        };
        let explain = async |(sql, binds): (String, Binds)| {
            let printed = warehouse
                .answer(&(format!("EXPLAIN {sql}"), binds))
                .await
                .iter()
                .map(|batch| {
                    arrow::util::pretty::pretty_format_batches(std::slice::from_ref(batch))
                        .expect("a plan prints")
                        .to_string()
                })
                .collect::<String>();
            printed
                .split_once("physical_plan")
                .expect("a physical plan")
                .1
                .to_owned()
        };
        // Some operator line carries every needle.
        let has = |plan: &str, needles: &[&str]| {
            plan.lines()
                .any(|line| needles.iter().all(|needle| line.contains(needle)))
        };
        let count = |plan: &str, needles: &[&str]| {
            plan.lines()
                .filter(|line| needles.iter().all(|needle| line.contains(needle)))
                .count()
        };

        // Discovery and Run selection: one Experiment narrows every source,
        // supplied Runs narrow a cross-Experiment read, and the current-state
        // predicates apply only to the latest revision.
        let selected = explain(HistoryReader::select_sql(&exact)).await;
        let across = explain(HistoryReader::select_sql(&discovery)).await;
        for plan in [&selected, &across] {
            assert!(
                has(
                    plan,
                    &[
                        "FilterExec",
                        "row_number()",
                        "= 1",
                        "status@",
                        "= finished",
                        "started_at@",
                        "ended_at@",
                        "= core"
                    ]
                ),
                "{plan}"
            );
            assert_eq!(count(plan, &["FilterExec", "= finished"]), 1, "{plan}");
            // Parameter, association, metric-predicate and completeness
            // filters are semijoins, so no Run is repeated.
            assert_eq!(
                count(plan, &["join_type=LeftSemi, on=[(run_id@0, run_id@0)]"]),
                4,
                "{plan}"
            );
            // The only inner joins are the completeness counts, one row per
            // child row through the closed sequence.
            assert_eq!(
                count(plan, &["join_type=Inner"]),
                count(
                    plan,
                    &[
                        "join_type=Inner",
                        "filter=closed_sequence@1 >= run_sequence@0"
                    ]
                ),
                "{plan}"
            );
            assert!(
                has(plan, &["TopK(fetch=11)", "sort_value@", "run_id@"]),
                "{plan}"
            );
            assert!(
                has(
                    plan,
                    &[
                        "FilterExec",
                        "= max_depth",
                        "value_type@",
                        "= int",
                        "value_int@",
                        "= 8"
                    ]
                ),
                "{plan}"
            );
            assert!(
                has(plan, &["FilterExec", "associated_card_uid@", "= card"]),
                "{plan}"
            );
            // The metric predicate tests the ordered latest value.
            assert!(
                has(
                    plan,
                    &[
                        "FilterExec: first_value(observation.value) ORDER BY",
                        "> 0.5"
                    ]
                ),
                "{plan}"
            );
            // Only the two series read the chart bounds; the completeness
            // counts see every row through the closed sequence.
            assert_eq!(
                count(plan, &["FilterExec", "observed_at@", ">= 1800000000000000"]),
                2,
                "{plan}"
            );
            assert!(
                has(
                    plan,
                    &["join_type=LeftSemi", "closed_sequence@", ">= run_sequence@"]
                ),
                "{plan}"
            );
        }
        assert!(
            has(
                &selected,
                &[
                    "FilterExec: experiment_card_uid@0 = experiment-uid",
                    "run_sequence@"
                ]
            ),
            "{selected}"
        );
        assert!(!across.contains("experiment-uid"), "{across}");
        assert!(
            has(
                &across,
                &[
                    "FilterExec: run_id@",
                    &runs[0].to_string(),
                    &runs[1].to_string()
                ]
            ),
            "{across}"
        );

        // Readback and completeness: hydration reads the returned Runs,
        // counts four child kinds through the closed sequence without any
        // chart bound, and projects no column the page does not show.
        let recorded = explain(HistoryReader::recorded_sql(&runs)).await;
        assert!(!recorded.contains("observed_at"), "{recorded}");
        assert!(
            has(
                &recorded,
                &[
                    "FilterExec: run_id@",
                    &runs[0].to_string(),
                    &runs[1].to_string()
                ]
            ),
            "{recorded}"
        );
        assert_eq!(
            count(&recorded, &["CASE WHEN seen@", "IS NOT NULL"]),
            4,
            "{recorded}"
        );
        let latest = explain(HistoryReader::latest_sql(
            Scope::Runs(&runs),
            Interval {
                from: Some(at(0)),
                before: Some(at(9)),
            },
        ))
        .await;
        assert!(!latest.contains("row_number"), "{latest}");
        assert!(
            has(
                &latest,
                &[
                    "FilterExec",
                    &runs[0].to_string(),
                    "observed_at@",
                    ">= 1800000000000000",
                    "< 1800000009000000"
                ]
            ),
            "{latest}"
        );
        let fixed = explain(HistoryReader::parameters_sql(Scope::Runs(&runs))).await;
        assert!(
            has(
                &fixed,
                &["FilterExec: run_id@", "projection=[run_id@", "value_json@"]
            ),
            "{fixed}"
        );
        assert!(!fixed.contains("wyrd_ingested_at"), "{fixed}");
        let hardware = explain(HistoryReader::hardware_sql(runs[0])).await;
        assert!(
            has(&hardware, &["FilterExec: run_id@", "projection=[name@0]"]),
            "{hardware}"
        );
        assert!(
            has(
                &hardware,
                &["AggregateExec", "gby=[name@0 as name], aggr=[]"]
            ),
            "{hardware}"
        );
        let associated = explain(HistoryReader::associations_sql(runs[0])).await;
        assert!(
            has(
                &associated,
                &["FilterExec: run_id@", "projection=[associated_card_uid@"]
            ),
            "{associated}"
        );
        assert!(!associated.contains("experiment_card_uid"), "{associated}");

        // A history page filters its Run, series, bound and keyset at the
        // source and stops at the page.
        let page = explain(HistoryReader::metric_history_sql(
            runs[0],
            "auc",
            Interval {
                from: Some(at(0)),
                before: None,
            },
            HistoryOrder {
                keys: MetricHistoryOrder::default(),
                direction: SortDirection::Asc,
            },
            Some(&[1, 2, 3, 4]),
            3,
        ))
        .await;
        assert!(
            has(
                &page,
                &[
                    "FilterExec: run_id@",
                    "name@",
                    "= auc",
                    "observed_at@",
                    "run_sequence@0 > 1 OR"
                ]
            ),
            "{page}"
        );
        assert!(
            has(
                &page,
                &[
                    "TopK(fetch=3)",
                    "run_sequence@0 ASC",
                    "record_ordinal@1 ASC"
                ]
            ),
            "{page}"
        );

        // An output count reads one table for the checked Run's exact
        // Experiment through its closed sequence.
        let check = OutputCheck {
            run: runs[0],
            table_uid: String::new(),
            experiment_uid: EXPERIMENT.to_owned(),
            closed_sequence: 4,
            expected: 1,
        };
        let output = explain(output_sql("bifrost.datasets.predictions", &[check])).await;
        assert!(
            has(
                &output,
                &[
                    "FilterExec: run_id@",
                    "experiment_card_uid@",
                    "= experiment-uid",
                    "run_sequence@",
                    "<= 4",
                    "projection=[run_id@"
                ]
            ),
            "{output}"
        );
        assert!(
            has(&output, &["AggregateExec", "count(Int64(1))"]),
            "{output}"
        );
    }
    /// A hardware sample page, the bounded chart query over
    /// `bifrost.experiments.hardware`, filters its exact Experiment, Run,
    /// measurement, lower bound and keyset at the source, projects only the
    /// sample, its producer and resource and its continuation, and stops at
    /// the page in time, sequence and ordinal order.
    #[tokio::test]
    async fn a_hardware_sample_page_filters_and_stops_at_its_source() {
        let warehouse = Warehouse::new();
        let mut binds = Binds::default();
        let sql = format!(
            "EXPLAIN SELECT CAST(observed_at AS BIGINT) AS observed_micros, value, producer_id, \
                    resource_key, run_sequence, record_ordinal \
               FROM bifrost.experiments.hardware \
              WHERE experiment_card_uid = {} AND run_id = {} AND name = {} \
                AND CAST(observed_at AS BIGINT) >= {} \
                AND (CAST(observed_at AS BIGINT) > {after} \
                     OR (CAST(observed_at AS BIGINT) = {after} AND (run_sequence > {sequence} \
                         OR (run_sequence = {sequence} AND record_ordinal > {ordinal})))) \
              ORDER BY observed_at, run_sequence, record_ordinal LIMIT 2",
            binds.text(EXPERIMENT),
            binds.text(&Uuid::from_u128(1).to_string()),
            binds.text("cpu.utilization"),
            binds.bind(QueryParam::Int(1_800_000_000_000_000)),
            after = binds.bind(QueryParam::Int(1_800_000_060_000_000)),
            sequence = binds.bind(QueryParam::Int(2)),
            ordinal = binds.bind(QueryParam::Int(1)),
        );
        let plan = warehouse
            .answer(&(sql, binds))
            .await
            .iter()
            .map(|batch| {
                arrow::util::pretty::pretty_format_batches(std::slice::from_ref(batch))
                    .expect("a plan prints")
                    .to_string()
            })
            .collect::<String>();
        let plan = plan.split_once("physical_plan").expect("a physical plan").1;
        let has = |needles: &[&str]| {
            plan.lines()
                .any(|line| needles.iter().all(|needle| line.contains(needle)))
        };
        assert!(
            has(&[
                "FilterExec",
                "experiment_card_uid@",
                "= experiment-uid",
                &Uuid::from_u128(1).to_string(),
                "= cpu.utilization",
                ">= 1800000000000000",
                "> 1800000060000000",
                "run_sequence@",
                "record_ordinal@",
            ]),
            "{plan}"
        );
        assert!(
            has(&[
                "TopK(fetch=2)",
                "observed_at@",
                "run_sequence@",
                "record_ordinal@"
            ]),
            "{plan}"
        );
        // The source filter keeps exactly the six columns the page needs.
        let kept: Vec<&str> = plan
            .lines()
            .find(|line| line.contains("FilterExec") && line.contains("= cpu.utilization"))
            .and_then(|line| line.split_once("projection=["))
            .and_then(|(_, kept)| kept.split_once(']'))
            .expect("the filter projects")
            .0
            .split(", ")
            .map(|column| column.split('@').next().unwrap_or(column))
            .collect();
        assert_eq!(
            kept,
            [
                "observed_at",
                "value",
                "producer_id",
                "resource_key",
                "run_sequence",
                "record_ordinal"
            ],
            "{plan}"
        );
    }
}
