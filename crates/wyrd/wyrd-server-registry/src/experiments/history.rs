//! Tracking history in the six `bifrost.experiments` tables.
//!
//! [`Operation`] projects what one accepted Run operation records into the
//! rows of each table. [`HistoryReader`] is the one owner of every recorded
//! read: it selects, filters, orders and pages Runs, and reads a Run's
//! revision, parameters, metrics, hardware names, artifacts, files, and
//! registered Cards, all in Bifrost under the tenant's SYSTEM principal after
//! the caller's own authorization. Nothing here decides whether an operation
//! is accepted: the Run's write coordination does, before any row is staged,
//! and no read here consults it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use arrow::array::{
    Array as _, ArrayRef, AsArray as _, BooleanArray, Float64Array, Int64Array, ListArray,
    RecordBatch, StringArray, StructArray, TimestampMicrosecondArray, new_null_array,
};
use arrow::buffer::OffsetBuffer;
use arrow::datatypes::{DataType, Field, Float64Type, Int64Type, Schema, TimestampMicrosecondType};
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::tables::DomainTable;
use bifrost_oracle::tables::experiments::{
    ArtifactsTable, EXPERIMENT_CARD_UID, HardwareTable, MetricsTable, ParametersTable,
    RECORD_ORDINAL, RUN_SEQUENCE, RUN_STARTED_AT, RunCardsTable, RunsTable,
};
use bifrost_oracle::tables::storage::{ObjectOrigin, ObjectState, ObjectsTable};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_queue::variant::{EncodedVariant, VariantColumnBuilder, variant_cell_to_json};
use wyrd_spec::DataTenantId;
use wyrd_spec::card::ParameterValue;
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{
    Comparison, HardwareLimitation, HardwareMeasurement, HardwareSample, Metric,
    MetricHistoryOrder, Parameter, RunArtifactKind, RunStatus, SortDirection,
};
use wyrd_spec::metadata::Labels;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::{BifrostQueryRequest, QueryParam, QueryTerminalOutcome};
use wyrd_spec::vala::managed_columns::{
    RUN_ID, SUBJECT_CARD_UID, SUBJECT_KIND, SUBJECT_NAME, SUBJECT_VERSION, WORKLOAD_CARD_UID,
    WYRD_INGESTED_AT,
};
use wyrd_sql::queries::auth::service_accounts::system_principal_id;

use crate::state::RegistryState;
use wyrd_server_auth::{Caller, StreamAuthority, SystemReadAuthority};
use wyrd_server_bifrost::{AuthorizedQueryRunner, TABLE_NOT_FOUND};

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

/// Disjoint reference target of one `bifrost.experiments.artifacts` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ArtifactTarget {
    /// Physical storage path of an uploaded file or plot.
    File {
        /// Storage path in `bifrost.storage.objects`.
        storage_path: String,
    },
    /// Native Bifrost table reference.
    Table {
        /// Resolved Bifrost table UID.
        table_uid: String,
        /// Resolved Bifrost table name.
        table_name: String,
    },
}

impl ArtifactTarget {
    /// Wire kind discriminator.
    const fn kind(&self) -> RunArtifactKind {
        match self {
            Self::File { .. } => RunArtifactKind::File,
            Self::Table { .. } => RunArtifactKind::Table,
        }
    }
}

/// One output reference row in `bifrost.experiments.artifacts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ArtifactRow {
    /// Run-relative logical output path.
    pub path: String,
    /// Disjoint file or table reference target.
    pub target: ArtifactTarget,
    /// When the server recorded the reference.
    pub recorded_at: DateTime<Utc>,
}

/// One registered Card row in `bifrost.experiments.run_cards`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RunCardRow {
    /// The registered Card version UID.
    pub card_uid: String,
    /// The registered Card's kind, as its wire name.
    pub card_kind: String,
    /// The registered Card's name.
    pub card_name: String,
    /// The registered Card's version.
    pub card_version: String,
    /// When the server recorded the link.
    pub recorded_at: DateTime<Utc>,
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
    /// Sequence of the terminal operation, on a terminal revision only.
    pub closed_sequence: Option<i64>,
    /// When this revision was recorded.
    pub recorded_at: DateTime<Utc>,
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
}

/// One Run as Bifrost currently shows it: its latest visible revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecordedRun {
    /// The Run.
    pub run_id: Uuid,
    /// The Run's exact Experiment version.
    pub experiment_uid: String,
    /// The latest visible revision.
    pub revision: Revision,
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
                "name" => texts(measurements.iter().map(|row| Some(row.name.as_str()))),
                "value" => Arc::new(Float64Array::from_iter_values(
                    measurements.iter().map(|row| row.value),
                )),
                "observed_at" => instants(measurements.iter().map(|row| Some(row.observed_at))),
                _ => return Ok(None),
            }))
        })
    }

    /// The file/plot and native table output references the operation
    /// recorded, in request order.
    ///
    /// # Errors
    /// Returns an internal error when the rows cannot be built.
    pub(super) fn artifacts(&self, artifacts: &[ArtifactRow]) -> Result<RecordBatch, WyrdError> {
        self.batch::<ArtifactsTable>(artifacts.len(), |name| {
            Ok(Some(match name {
                RECORD_ORDINAL => Self::ordinals(artifacts.len()),
                "path" => texts(artifacts.iter().map(|row| Some(row.path.as_str()))),
                "kind" => texts(artifacts.iter().map(|row| Some(row.target.kind().as_str()))),
                "storage_path" => texts(artifacts.iter().map(|row| match &row.target {
                    ArtifactTarget::File { storage_path } => Some(storage_path.as_str()),
                    ArtifactTarget::Table { .. } => None,
                })),
                "table_uid" => texts(artifacts.iter().map(|row| match &row.target {
                    ArtifactTarget::Table { table_uid, .. } => Some(table_uid.as_str()),
                    ArtifactTarget::File { .. } => None,
                })),
                "table_name" => texts(artifacts.iter().map(|row| match &row.target {
                    ArtifactTarget::Table { table_name, .. } => Some(table_name.as_str()),
                    ArtifactTarget::File { .. } => None,
                })),
                "recorded_at" => instants(artifacts.iter().map(|row| Some(row.recorded_at))),
                _ => return Ok(None),
            }))
        })
    }

    /// The registered Cards the operation linked to the Run.
    ///
    /// # Errors
    /// Returns an internal error when the rows cannot be built.
    pub(super) fn run_cards(&self, cards: &[RunCardRow]) -> Result<RecordBatch, WyrdError> {
        self.batch::<RunCardsTable>(cards.len(), |name| {
            Ok(Some(match name {
                "card_uid" => texts(cards.iter().map(|row| Some(row.card_uid.as_str()))),
                "card_kind" => texts(cards.iter().map(|row| Some(row.card_kind.as_str()))),
                "card_name" => texts(cards.iter().map(|row| Some(row.card_name.as_str()))),
                "card_version" => texts(cards.iter().map(|row| Some(row.card_version.as_str()))),
                "recorded_at" => instants(cards.iter().map(|row| Some(row.recorded_at))),
                _ => return Ok(None),
            }))
        })
    }

    /// The Run's state after the operation, as its one revision row.
    ///
    /// # Errors
    /// Returns an internal error when the row cannot be built.
    pub(super) fn revision(&self, revision: &Revision) -> Result<RecordBatch, WyrdError> {
        let parent = revision.parent_run_id.map(|parent| parent.to_string());
        self.batch::<RunsTable>(1, |name| {
            Ok(Some(match name {
                "experiment_name" => texts([Some(revision.experiment_name.as_str())]),
                "experiment_version" => texts([Some(revision.experiment_version.as_str())]),
                "run_name" => texts([revision.run_name.as_deref()]),
                "parent_run_id" => texts([parent.as_deref()]),
                "status" => texts([Some(revision.status.as_str())]),
                "started_at" => instants([Some(revision.started_at)]),
                "ended_at" => instants([revision.ended_at]),
                "closed_sequence" => Arc::new(Int64Array::from(vec![revision.closed_sequence])),
                "recorded_at" => instants([Some(revision.recorded_at)]),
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

/// One recorded output reference from `bifrost.experiments.artifacts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecordedArtifact {
    /// The artifact reference row.
    pub row: ArtifactRow,
    /// Sequence of the operation that recorded it.
    pub sequence: i64,
    /// Position within that operation.
    pub ordinal: i64,
}

/// What a read currently sees of one Run's parameters and latest metrics.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct RunHistory {
    /// Parameters by name, using the earliest recorded value per name.
    pub parameters: BTreeMap<String, ParameterValue>,
    /// The latest observation of each metric series, by name.
    pub latest: Vec<RecordedMetric>,
}

/// One completed stored file of a Run's current file artifact output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoredFile {
    /// Run-relative path.
    pub path: String,
    /// Logical output path the file is bound at.
    pub output_path: String,
    /// The Artifact Card version holding the file.
    pub card_uid: String,
    /// Shared subject kind dimension, when stamped.
    pub subject_kind: Option<String>,
    /// Shared subject name dimension, when stamped.
    pub subject_name: Option<String>,
    /// Shared subject version dimension, when stamped.
    pub subject_version: Option<String>,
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

/// One page of a Run's stored files: which storage paths are bound where, the
/// listing's filters, and where the previous page ended.
#[derive(Debug, Clone, Copy)]
pub(super) struct FilePage<'a> {
    /// `(storage_path, output_path)` of each current file artifact output.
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

/// One metric series of a batched history page and where it continues.
#[derive(Debug, Clone, Copy)]
pub(super) struct SeriesPage<'a> {
    /// The Run that recorded the series.
    pub run: Uuid,
    /// Metric name.
    pub name: &'a str,
    /// The order keys of the previous page's last observation.
    pub after: Option<[i64; 4]>,
}

/// One path of a Run whose current output is a native table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TableOutput {
    /// Run-relative logical path.
    pub path: String,
    /// Resolved Bifrost table UID.
    pub table_uid: String,
    /// Resolved Bifrost table name.
    pub table_name: String,
    /// When the server recorded the reference.
    pub recorded_at: DateTime<Utc>,
    /// Sequence of the operation that recorded it.
    pub sequence: i64,
    /// Position within that operation.
    pub ordinal: i64,
}

/// Which of a Run's paths a [`TableOutput`] read is about.
#[derive(Debug, Clone, Copy)]
pub(super) enum TablePaths<'a> {
    /// The one exact path.
    At(&'a str),
    /// Every path after this one, or all of them.
    After(Option<&'a str>),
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

    /// Put `points` in this order.
    fn sort(self, points: &mut [RecordedMetric]) {
        points.sort_by_key(|point| self.key(point));
        if self.direction == SortDirection::Desc {
            points.reverse();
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
    /// Parameters the Run must have recorded with these first values.
    pub parameters: &'a BTreeMap<String, ParameterValue>,
    /// Exact registered Card UIDs the Run must have recorded in `run_cards`.
    pub cards: Vec<&'a str>,
    /// Conditions on the Run's latest metric values.
    pub metrics: Vec<SeriesPredicate<'a>>,
    /// The sorted value.
    pub order_by: OrderBy<'a>,
    /// The direction of the sorted value; the Run id always ascends.
    pub direction: SortDirection,
    /// The sorted value and Run the previous page ended at.
    pub after: Option<(Option<SortKey>, Uuid)>,
    /// Most Runs selected.
    pub limit: usize,
}

/// Reads tracking history for one tenant.
pub(super) struct HistoryReader {
    /// Runs each query under the tenant's SYSTEM read authority.
    query: AuthorizedQueryRunner,
    /// Longest one query may run.
    budget: Duration,
    /// The live authority of the caller this read answers, when it answers one.
    caller: Option<StreamAuthority>,
}

impl HistoryReader {
    /// A reader whose answer goes to `caller`, whose authority is admitted
    /// before anything is read. Hand every answer over with [`Self::release`].
    ///
    /// # Errors
    /// Returns the errors of [`Self::open`], and `WYRD_PERMISSION_401_UNAUTHENTICATED`
    /// or `WYRD_AUTH_503_AUTHORIZATION_UNAVAILABLE` when the caller's authority
    /// changed since the request was authenticated or cannot be confirmed.
    pub(super) async fn open_for(
        state: &RegistryState,
        caller: &Caller,
    ) -> Result<Self, WyrdError> {
        let authority = state.auth.admit_stream(caller).await?;
        Ok(Self {
            caller: authority,
            ..Self::open(state, caller.data_tenant_id).await?
        })
    }

    /// `answer`, once the caller's authority is confirmed unchanged since the
    /// reader opened. The SYSTEM reads behind it cannot notice a revocation.
    ///
    /// # Errors
    /// Returns `WYRD_PERMISSION_401_UNAUTHENTICATED` when the caller's
    /// authority changed while the answer was read, and
    /// `WYRD_AUTH_503_AUTHORIZATION_UNAVAILABLE` when it cannot be confirmed.
    pub(super) async fn release<T>(self, answer: T) -> Result<T, WyrdError> {
        if let Some(mut authority) = self.caller {
            authority.revalidate().await?;
        }
        Ok(answer)
    }

    /// A reader of `tenant`'s tracking tables through `state`.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when the SYSTEM
    /// principal or its read authority is unavailable, and registry errors.
    pub(super) async fn open(
        state: &RegistryState,
        tenant: DataTenantId,
    ) -> Result<Self, WyrdError> {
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
            ArtifactsTable::NAME,
            RunCardsTable::NAME,
        ]
        .map(|name| TableRef::new(BifrostNamespace::Experiments, name))
        .to_vec();
        // A Run's output files join `bifrost.storage.objects` by `storage_path`.
        tables.push(TableRef::new(BifrostNamespace::Storage, ObjectsTable::NAME));
        let system = system.map(wyrd_runtime::principal::PrincipalId::new);
        let read =
            SystemReadAuthority::resolve(&state.bifrost, &state.postgres, tenant, system, &tables)
                .await
                .map_err(|error| unavailable(&error))?;
        Ok(Self::reading_with(state, read))
    }

    /// A reader through `state` under `authority`, a tenant SYSTEM read
    /// authority the caller already resolved.
    pub(super) fn reading_with(state: &RegistryState, authority: SystemReadAuthority) -> Self {
        Self {
            query: AuthorizedQueryRunner::new(
                Arc::clone(&state.bifrost),
                authority.into_context(),
                CancellationToken::new(),
            ),
            budget: state.settings.limits.timeout / 2,
            caller: None,
        }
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
        caller: &AuthorizedQueryRunner,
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
                return Err(WyrdError::from(BifrostError::QueryVisibilityUnavailable));
            }
            Ok(_) => {}
        }
        Ok(Some(batches))
    }

    /// Each of `runs` Bifrost shows a revision of, as recorded; a Run with
    /// no visible revision is absent.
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
        Ok(recorded)
    }

    /// One page of the Runs `selection` selects, in its order: each Run's
    /// id and sorted value.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn select(
        &self,
        selection: &Selection<'_>,
    ) -> Result<Vec<(Uuid, Option<SortKey>)>, WyrdError> {
        let batches = self.rows(Self::select_sql(selection)).await?;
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

    /// The distinct names of the hardware measurements each of `runs`
    /// recorded, in name order; never the samples themselves. A Run that
    /// recorded none is absent.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn hardware_measurements(
        &self,
        runs: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<String>>, WyrdError> {
        let batches = self.rows(Self::hardware_sql(runs)).await?;
        let mut names: HashMap<Uuid, Vec<String>> = HashMap::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                names
                    .entry(run(batch, row)?)
                    .or_default()
                    .push(required(batch, "name", row)?);
            }
        }
        for names in names.values_mut() {
            names.sort();
        }
        Ok(names)
    }

    /// Up to `limit` hardware samples of `recorded`, strictly after the
    /// `(observed micros, sequence, ordinal)` keys `after`, in that order.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn hardware_samples(
        &self,
        recorded: &RecordedRun,
        after: Option<[i64; 3]>,
        limit: usize,
    ) -> Result<Vec<HardwareSample>, WyrdError> {
        let batches = self
            .rows(Self::hardware_samples_sql(recorded, after, limit))
            .await?;
        let mut samples = Vec::new();
        for batch in &batches {
            let values = column(batch, "value")?
                .as_primitive_opt::<Float64Type>()
                .ok_or_else(|| internal("a hardware value is not a float"))?;
            for row in 0..batch.num_rows() {
                samples.push(HardwareSample {
                    name: required(batch, "name", row)?,
                    value: values.value(row),
                    observed_at: instant(batch, "observed_at", row)?,
                    run_sequence: int(batch, RUN_SEQUENCE, row)?,
                    record_ordinal: int(batch, RECORD_ORDINAL, row)?,
                });
            }
        }
        samples.sort_by_key(|sample| {
            (
                sample.observed_at,
                sample.run_sequence,
                sample.record_ordinal,
            )
        });
        Ok(samples)
    }

    /// Up to `limit` of the paths `paths` selects whose current output in
    /// `recorded` is a native table, in path order.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn tables(
        &self,
        recorded: &RecordedRun,
        paths: TablePaths<'_>,
        limit: usize,
    ) -> Result<Vec<TableOutput>, WyrdError> {
        let batches = self.rows(Self::tables_sql(recorded, paths, limit)).await?;
        let mut tables = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                tables.push(TableOutput {
                    path: required(batch, "path", row)?,
                    table_uid: required(batch, "table_uid", row)?,
                    table_name: required(batch, "table_name", row)?,
                    recorded_at: instant(batch, "recorded_at", row)?,
                    sequence: int(batch, RUN_SEQUENCE, row)?,
                    ordinal: int(batch, RECORD_ORDINAL, row)?,
                });
            }
        }
        tables.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(tables)
    }

    /// Every output reference `run` recorded in `bifrost.experiments.artifacts`,
    /// scoped by its actual `started_at`, in `(run_sequence, record_ordinal)`
    /// order.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn artifacts(
        &self,
        run: Uuid,
        started_at: DateTime<Utc>,
    ) -> Result<Vec<RecordedArtifact>, WyrdError> {
        let batches = self.rows(Self::artifacts_sql(run, started_at)).await?;
        let mut artifacts = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                let kind_str = required(batch, "kind", row)?;
                let kind = RunArtifactKind::parse(&kind_str)
                    .ok_or_else(|| internal("an artifact has an unknown kind"))?;
                let target = match kind {
                    RunArtifactKind::File => ArtifactTarget::File {
                        storage_path: required(batch, "storage_path", row)?,
                    },
                    RunArtifactKind::Table => ArtifactTarget::Table {
                        table_uid: required(batch, "table_uid", row)?,
                        table_name: required(batch, "table_name", row)?,
                    },
                };
                artifacts.push(RecordedArtifact {
                    row: ArtifactRow {
                        path: required(batch, "path", row)?,
                        target,
                        recorded_at: instant(batch, "recorded_at", row)?,
                    },
                    sequence: int(batch, RUN_SEQUENCE, row)?,
                    ordinal: int(batch, RECORD_ORDINAL, row)?,
                });
            }
        }
        artifacts.sort_by_key(|artifact| (artifact.sequence, artifact.ordinal));
        Ok(artifacts)
    }

    /// Every registered Card each of `runs` recorded in
    /// `bifrost.experiments.run_cards`, scoped by their actual starts. A Run
    /// that recorded none is absent.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn run_cards(
        &self,
        runs: &[(Uuid, DateTime<Utc>)],
    ) -> Result<HashMap<Uuid, Vec<RunCardRow>>, WyrdError> {
        if runs.is_empty() {
            return Ok(HashMap::new());
        }
        let batches = self.rows(Self::run_cards_sql(runs)).await?;
        let mut cards: HashMap<Uuid, Vec<RunCardRow>> = HashMap::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                cards.entry(run(batch, row)?).or_default().push(RunCardRow {
                    card_uid: required(batch, "card_uid", row)?,
                    card_kind: required(batch, "card_kind", row)?,
                    card_name: required(batch, "card_name", row)?,
                    card_version: required(batch, "card_version", row)?,
                    recorded_at: instant(batch, "recorded_at", row)?,
                });
            }
        }
        Ok(cards)
    }

    /// One page of the completed files of the file artifacts `page` binds by
    /// `storage_path`, in `(path, output_path)` order.
    ///
    /// A deleted object or Card lists nothing, and a file recorded complete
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
                    subject_kind: text(batch, SUBJECT_KIND, row)?,
                    subject_name: text(batch, SUBJECT_NAME, row)?,
                    subject_version: text(batch, SUBJECT_VERSION, row)?,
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

    /// The query for one [`FilePage`]: file-kind artifacts joined with
    /// `bifrost.storage.objects` by `storage_path`, folded to one latest
    /// completed row per undeleted object/Card, then filtered and paged.
    fn files_sql(page: FilePage<'_>) -> (String, Binds) {
        let mut binds = Binds::default();
        let mut storage_paths = Vec::new();
        let mut rows = Vec::new();
        for (storage_path, output) in page.bound {
            let sp = binds.text(storage_path);
            rows.push(format!("({sp}, {})", binds.text(output)));
            storage_paths.push(sp);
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
            "WITH bound (storage_path, output_path) AS (VALUES {rows}), \
             objects AS (SELECT storage_path, {SUBJECT_CARD_UID}, {SUBJECT_KIND}, \
                                {SUBJECT_NAME}, {SUBJECT_VERSION}, relative_path, sha256, \
                                size_bytes, content_type, origin, state, recorded_at \
                           FROM bifrost.storage.objects \
                          WHERE storage_path IN ({storage_paths})), \
             live AS (SELECT * FROM (SELECT objects.*, row_number() OVER (\
                                    PARTITION BY storage_path \
                                    ORDER BY recorded_at DESC) AS pick \
                               FROM objects \
                              WHERE origin = '{file}' AND state = '{completed}' \
                                AND {SUBJECT_CARD_UID} IS NOT NULL \
                                AND storage_path NOT IN (\
                                    SELECT storage_path FROM objects \
                                     WHERE state = '{deleted}') \
                                AND {SUBJECT_CARD_UID} NOT IN (\
                                    SELECT {SUBJECT_CARD_UID} FROM bifrost.storage.objects \
                                     WHERE state = '{deleted}' \
                                       AND {SUBJECT_CARD_UID} IN (\
                                           SELECT DISTINCT {SUBJECT_CARD_UID} FROM objects \
                                            WHERE {SUBJECT_CARD_UID} IS NOT NULL))) \
                       WHERE pick = 1), \
             named AS (SELECT bound.output_path AS path, bound.output_path, \
                              live.{SUBJECT_CARD_UID}, live.{SUBJECT_KIND}, \
                              live.{SUBJECT_NAME}, live.{SUBJECT_VERSION}, \
                              live.relative_path, live.sha256, live.size_bytes, \
                              live.content_type, live.recorded_at \
                         FROM bound JOIN live ON live.storage_path = bound.storage_path) \
             SELECT * FROM named WHERE {conditions} \
             ORDER BY path, output_path LIMIT {limit}",
            rows = rows.join(", "),
            storage_paths = storage_paths.join(", "),
            file = ObjectOrigin::CardFile.as_str(),
            completed = ObjectState::Completed.as_str(),
            deleted = ObjectState::Deleted.as_str(),
            conditions = conditions.join(" AND "),
            limit = page.limit,
        );
        (sql, binds)
    }

    /// The query for every parameter the Runs in `scope` recorded, taking
    /// the earliest recorded row per `(run_id, name)` (lowest `run_sequence`).
    fn parameters_sql(scope: Scope<'_>) -> (String, Binds) {
        let mut binds = Binds::default();
        let sql = format!(
            "SELECT {RUN_ID}, name, value_type, value_int, value_float, value_string, \
                    value_bool, value_json \
               FROM (SELECT history.{RUN_ID}, history.name, history.value_type, \
                            history.value_int, history.value_float, history.value_string, \
                            history.value_bool, history.value_json, \
                            row_number() OVER (\
                                PARTITION BY history.{RUN_ID}, history.name \
                                ORDER BY history.{RUN_SEQUENCE} ASC, \
                                         history.{WYRD_INGESTED_AT} ASC) AS pick \
                       FROM bifrost.experiments.parameters AS history WHERE {}) AS first_params \
              WHERE pick = 1",
            scope.bind(&mut binds).on("history")
        );
        (sql, binds)
    }

    /// The query for the distinct names of the hardware measurements each of
    /// `runs` recorded.
    fn hardware_sql(runs: &[Uuid]) -> (String, Binds) {
        let mut binds = Binds::default();
        let sql = format!(
            "SELECT DISTINCT {RUN_ID}, name FROM bifrost.experiments.hardware AS history \
             WHERE {}",
            Scope::Runs(runs).bind(&mut binds).on("history")
        );
        (sql, binds)
    }

    /// The query for up to `limit` hardware samples of `recorded` strictly
    /// after `after`, in observation, sequence and ordinal order.
    fn hardware_samples_sql(
        recorded: &RecordedRun,
        after: Option<[i64; 3]>,
        limit: usize,
    ) -> (String, Binds) {
        let mut binds = Binds::default();
        let mut filters = vec![
            format!(
                "{EXPERIMENT_CARD_UID} = {}",
                binds.text(&recorded.experiment_uid)
            ),
            format!("{RUN_ID} = {}", binds.text(&recorded.run_id.to_string())),
        ];
        if let Some(after) = after {
            let [at, sequence, ordinal] = after.map(|key| binds.bind(QueryParam::Int(key)));
            filters.push(format!(
                "(observed_at > to_timestamp_micros({at}) \
                  OR (observed_at = to_timestamp_micros({at}) \
                      AND ({RUN_SEQUENCE} > {sequence} \
                           OR ({RUN_SEQUENCE} = {sequence} AND {RECORD_ORDINAL} > {ordinal}))))"
            ));
        }
        let sql = format!(
            "SELECT name, value, observed_at, {RUN_SEQUENCE}, {RECORD_ORDINAL} \
               FROM bifrost.experiments.hardware WHERE {} \
              ORDER BY observed_at, {RUN_SEQUENCE}, {RECORD_ORDINAL} LIMIT {limit}",
            filters.join(" AND ")
        );
        (sql, binds)
    }

    /// The query for up to `limit` paths of `recorded` whose greatest
    /// `(sequence, ordinal)` selection is a native table.
    ///
    /// The selection is made before the kind is looked at, so a file that
    /// replaced a table hides it instead of uncovering its older reference.
    fn tables_sql(recorded: &RecordedRun, paths: TablePaths<'_>, limit: usize) -> (String, Binds) {
        let mut binds = Binds::default();
        let mut filters = vec![
            Scope::Runs(&[recorded.run_id])
                .bind(&mut binds)
                .on("history"),
            format!(
                "history.{RUN_STARTED_AT} = to_timestamp_micros({})",
                binds.bind(QueryParam::Int(
                    recorded.revision.started_at.timestamp_micros()
                ))
            ),
        ];
        match paths {
            TablePaths::At(path) => filters.push(format!("path = {}", binds.text(path))),
            TablePaths::After(Some(path)) => {
                filters.push(format!("path > {}", binds.text(path)));
            }
            TablePaths::After(None) => {}
        }
        let sql = format!(
            "SELECT path, table_uid, table_name, recorded_at, {RUN_SEQUENCE}, {RECORD_ORDINAL} \
               FROM (SELECT path, kind, table_uid, table_name, recorded_at, \
                            {RUN_SEQUENCE}, {RECORD_ORDINAL}, \
                            row_number() OVER (PARTITION BY path \
                                ORDER BY {RUN_SEQUENCE} DESC, {RECORD_ORDINAL} DESC) AS pick \
                       FROM bifrost.experiments.artifacts AS history WHERE {}) AS outputs \
              WHERE pick = 1 AND kind = '{}' ORDER BY path LIMIT {limit}",
            filters.join(" AND "),
            RunArtifactKind::Table.as_str(),
        );
        (sql, binds)
    }

    /// The query for every output reference `run` recorded in
    /// `bifrost.experiments.artifacts`, scoped by `run_started_at`.
    fn artifacts_sql(run: Uuid, started_at: DateTime<Utc>) -> (String, Binds) {
        let mut binds = Binds::default();
        let sql = format!(
            "SELECT path, kind, storage_path, table_uid, table_name, recorded_at, \
                    {RUN_SEQUENCE}, {RECORD_ORDINAL} \
               FROM bifrost.experiments.artifacts AS history \
              WHERE {} AND history.{RUN_STARTED_AT} = to_timestamp_micros({})",
            Scope::Runs(&[run]).bind(&mut binds).on("history"),
            binds.bind(QueryParam::Int(started_at.timestamp_micros())),
        );
        (sql, binds)
    }

    /// The query for every registered Card each of `runs` recorded in
    /// `bifrost.experiments.run_cards`, paired with each Run's exact
    /// `run_started_at`.
    fn run_cards_sql(runs: &[(Uuid, DateTime<Utc>)]) -> (String, Binds) {
        let mut binds = Binds::default();
        if runs.is_empty() {
            return (
                format!(
                    "SELECT {RUN_ID}, card_uid, card_kind, card_name, card_version, recorded_at \
                       FROM bifrost.experiments.run_cards AS history \
                      WHERE false"
                ),
                binds,
            );
        }
        let pairs: Vec<String> = runs
            .iter()
            .map(|(id, at)| {
                let id_bind = binds.text(&id.to_string());
                let at_bind = binds.bind(QueryParam::Int(at.timestamp_micros()));
                format!(
                    "(history.{RUN_ID} = {id_bind} AND history.{RUN_STARTED_AT} = to_timestamp_micros({at_bind}))"
                )
            })
            .collect();
        let sql = format!(
            "SELECT {RUN_ID}, card_uid, card_kind, card_name, card_version, recorded_at \
               FROM bifrost.experiments.run_cards AS history \
              WHERE {}",
            pairs.join(" OR "),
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

    /// The query for each of `runs` as recorded: its highest-sequence
    /// revision.
    fn recorded_sql(runs: &[Uuid]) -> (String, Binds) {
        let mut binds = Binds::default();
        let scope = Scope::Runs(runs).bind(&mut binds);
        let sql = format!(
            "WITH {} SELECT latest.{RUN_ID}, latest.{EXPERIMENT_CARD_UID}, \
                    experiment_name, experiment_version, run_name, parent_run_id, status, \
                    started_at, ended_at, closed_sequence, recorded_at, \
                    description, labels, source_repository_uid, source_repository_name, \
                    source_repository_version, source_commit, source_uri, source_dirty, \
                    hardware_enabled, hardware_limitations \
               FROM latest",
            Self::latest_cte(&scope),
        );
        (sql, binds)
    }

    /// The query for one page of the Runs `selection` selects: each Run's
    /// id and sorted value, in the search order.
    ///
    /// Every filter and the continuation apply before the order and the
    /// limit, so the limit bounds the page and never the history searched.
    /// A Run without the sorted value follows every Run that has one in
    /// either direction, and the Run id breaks every tie. A time is ordered
    /// as its exact microseconds.
    fn select_sql(selection: &Selection<'_>) -> (String, Binds) {
        let mut binds = Binds::default();
        let scope = selection
            .experiment_uid
            .map_or(Scope::Tenant, Scope::Experiment)
            .bind(&mut binds);
        let mut projections = vec![Self::latest_cte(&scope)];
        if !selection.parameters.is_empty() {
            projections.push(format!(
                "first_params AS (SELECT {RUN_ID}, name, value_type, value_int, value_float, \
                                         value_string, value_bool, value_json \
                   FROM (SELECT history.{RUN_ID}, history.name, history.value_type, \
                                history.value_int, history.value_float, history.value_string, \
                                history.value_bool, history.value_json, \
                                row_number() OVER (\
                                    PARTITION BY history.{RUN_ID}, history.name \
                                    ORDER BY history.{RUN_SEQUENCE} ASC, \
                                             history.{WYRD_INGESTED_AT} ASC) AS pick \
                           FROM bifrost.experiments.parameters AS history WHERE {}) AS ranked \
                  WHERE pick = 1)",
                scope.on("history")
            ));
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
            filters.push(format!(
                "latest.{RUN_ID} IN (SELECT history.{RUN_ID} FROM first_params AS history \
                  WHERE history.name = {} AND {})",
                binds.text(name),
                Self::parameter_is("history", value, &mut binds)
            ));
        }
        for card_uid in &selection.cards {
            let filter = format!("history.card_uid = {}", binds.text(card_uid));
            filters.push(recorded(RunCardsTable::NAME, filter));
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

    /// The query for up to `limit` observations of each of `series` in
    /// `order`, each strictly after its own keys.
    ///
    /// The Run and name lists repeat what the series conditions imply so the
    /// scan prunes files on them.
    fn metric_histories_sql(
        series: &[SeriesPage<'_>],
        order: HistoryOrder,
        limit: usize,
    ) -> (String, Binds) {
        let mut binds = Binds::default();
        let (mut runs, mut names, mut pages) = (Vec::new(), Vec::new(), Vec::new());
        for page in series {
            let run = binds.text(&page.run.to_string());
            let name = binds.text(page.name);
            let beyond = page.after.map_or_else(String::new, |after| {
                format!(" AND {}", order.beyond(&after, &mut binds))
            });
            pages.push(format!("({RUN_ID} = {run} AND name = {name}{beyond})"));
            runs.push(run);
            names.push(name);
        }
        let sql = format!(
            "SELECT {columns} FROM (SELECT {columns}, row_number() OVER (\
                    PARTITION BY {RUN_ID}, name ORDER BY {order_by}) AS series_position \
               FROM bifrost.experiments.metrics \
              WHERE {RUN_ID} IN ({runs}) AND name IN ({names}) AND ({pages})) AS series \
              WHERE series_position <= {limit}",
            columns = Self::METRIC_COLUMNS,
            order_by = order.order_by(),
            runs = runs.join(", "),
            names = names.join(", "),
            pages = pages.join(" OR "),
        );
        (sql, binds)
    }

    /// Up to `limit` observations of each of `series`, in request order and
    /// each in `order` strictly after its own keys, read by one statement.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn metric_histories(
        &self,
        series: &[SeriesPage<'_>],
        order: HistoryOrder,
        limit: usize,
    ) -> Result<Vec<Vec<RecordedMetric>>, WyrdError> {
        let mut histories = vec![Vec::new(); series.len()];
        if series.is_empty() {
            return Ok(histories);
        }
        let batches = self
            .rows(Self::metric_histories_sql(series, order, limit))
            .await?;
        for batch in &batches {
            for row in 0..batch.num_rows() {
                let (run, point) = (run(batch, row)?, metric(batch, row)?);
                if let Some(index) = series
                    .iter()
                    .position(|page| page.run == run && page.name == point.name)
                {
                    histories[index].push(point);
                }
            }
        }
        for points in &mut histories {
            order.sort(points);
        }
        Ok(histories)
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
        order.sort(&mut points);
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
/// # Errors
/// Returns an internal error when a cell is malformed.
fn recorded_run(batch: &RecordBatch, row: usize) -> Result<RecordedRun, WyrdError> {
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
            closed_sequence: optional_int(batch, "closed_sequence", row)?,
            recorded_at: instant(batch, "recorded_at", row)?,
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
        },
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
mod tests;
