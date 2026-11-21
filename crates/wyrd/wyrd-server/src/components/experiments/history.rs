//! Tracking history in the four `bifrost.experiments` tables.
//!
//! [`Operation`] projects what one accepted Run operation records into the
//! rows of each table, and [`HistoryReader`] reads the recorded rows of a
//! set of Runs back under the tenant's SYSTEM principal, after the caller's
//! own authorization. Nothing here decides whether an operation is accepted:
//! the Run registration does, before any row is staged.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use arrow::array::{
    Array as _, ArrayRef, AsArray as _, BooleanArray, Float64Array, Int64Array, ListArray,
    RecordBatch, StringArray, StructArray, TimestampMicrosecondArray, new_null_array,
};
use arrow::buffer::OffsetBuffer;
use arrow::datatypes::{DataType, Field, Float64Type, Int64Type, Schema, TimestampMicrosecondType};
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::tables::DomainTable;
use vala_bifrost_redux::tables::experiments::{
    AssociationsTable, EXPERIMENT_CARD_UID, MetricsTable, ParametersTable, RECORD_ORDINAL,
    RUN_SEQUENCE, RunsTable,
};
use wyrd_queue::variant::{EncodedVariant, VariantColumnBuilder, variant_cell_to_json};
use wyrd_runtime::principal::PrincipalId;
use wyrd_spec::DataTenantId;
use wyrd_spec::card::ParameterValue;
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{CardRole, HardwareLimitation, Metric, Parameter};
use wyrd_spec::metadata::Labels;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_spec::vala::managed_columns::{
    RUN_ID, SUBJECT_CARD_UID, WORKLOAD_CARD_UID, WYRD_INGESTED_AT,
};
use wyrd_sql::queries::auth::service_accounts::system_principal_id;

use crate::query::scheduled::ScheduledQueryCaller;
use crate::state::AppState;
use crate::verification::authority::SystemReadAuthority;
use crate::verification::drift::ObservationWindow;
use crate::verification::inputs::TABLE_NOT_FOUND;

/// One accepted Run operation, the identity every row it records carries.
#[derive(Debug, Clone, Copy)]
pub(super) struct Operation<'a> {
    /// The Run.
    pub run_id: Uuid,
    /// The Run's exact Experiment version.
    pub experiment_uid: &'a str,
    /// The operation's accepted sequence.
    pub sequence: i64,
}

/// One metric observation with its context resolved to exact Card versions.
#[derive(Debug, Clone)]
pub(super) struct MetricRow<'a> {
    /// The observation.
    pub metric: &'a Metric,
    /// When the producer observed it.
    pub observed_at: DateTime<Utc>,
    /// The exact Model the value was measured for.
    pub model_uid: Option<String>,
    /// The exact Data the value was measured on.
    pub data_uid: Option<String>,
}

/// One Card association resolved to its exact Card version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AssociationRow {
    /// The associated Card version.
    pub card_uid: String,
    /// The associated Card's kind, as its wire name.
    pub card_kind: String,
    /// Whether the Run consumed or produced the Card.
    pub role: CardRole,
    /// The user's purpose for the Card.
    pub context: Option<String>,
    /// Run-relative path of a named output.
    pub path: Option<String>,
}

/// The whole current state of a Run, as one revision records it.
#[derive(Debug, Clone)]
pub(super) struct Revision<'a> {
    /// Display name.
    pub run_name: Option<&'a str>,
    /// Parent Run of a child trial.
    pub parent_run_id: Option<Uuid>,
    /// Lifecycle status, as its wire name.
    pub status: &'a str,
    /// When the Run started.
    pub started_at: DateTime<Utc>,
    /// When the Run ended.
    pub ended_at: Option<DateTime<Utc>>,
    /// The terminal operation's sequence, on the terminal revision.
    pub closed_sequence: Option<i64>,
    /// Description.
    pub description: Option<&'a str>,
    /// Current labels.
    pub labels: &'a Labels,
    /// Exact Repository version the producing code came from.
    pub source_repository_uid: Option<&'a str>,
    /// Producing commit.
    pub source_commit: Option<&'a str>,
    /// Producing source location, recorded and never fetched.
    pub source_uri: Option<&'a str>,
    /// Whether the producing tree had uncommitted changes.
    pub source_dirty: Option<bool>,
    /// Whether the producer sampled hardware.
    pub hardware_enabled: bool,
    /// Measurements the producer reported unavailable.
    pub hardware_limitations: &'a [HardwareLimitation],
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
    /// `rows` rows of table `T` in its staged schema: the Run, Experiment
    /// and sequence columns, each column `column` supplies, and nulls for
    /// the rest.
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
                "model_card_uid" => texts(metrics.iter().map(|row| row.model_uid.as_deref())),
                "data_card_uid" => texts(metrics.iter().map(|row| row.data_uid.as_deref())),
                _ => return Ok(None),
            }))
        })
    }

    /// The parameters the operation fixed.
    ///
    /// # Errors
    /// Returns an internal error when a value cannot be encoded.
    pub(super) fn parameters(&self, parameters: &[&Parameter]) -> Result<RecordBatch, WyrdError> {
        self.batch::<ParametersTable>(parameters.len(), |name| {
            Ok(Some(match name {
                "name" => texts(parameters.iter().map(|parameter| Some(parameter.name()))),
                "value" => {
                    let values: Vec<&ParameterValue> = parameters
                        .iter()
                        .map(|parameter| parameter.value())
                        .collect();
                    variants(&values)?
                }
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
                "card_uid" => texts(associations.iter().map(|row| Some(row.card_uid.as_str()))),
                "card_kind" => texts(associations.iter().map(|row| Some(row.card_kind.as_str()))),
                "role" => texts(associations.iter().map(|row| Some(row.role.as_str()))),
                "context" => texts(associations.iter().map(|row| row.context.as_deref())),
                "logical_path" => texts(associations.iter().map(|row| row.path.as_deref())),
                _ => return Ok(None),
            }))
        })
    }

    /// The Run's state after the operation, as its one revision row.
    ///
    /// # Errors
    /// Returns an internal error when the row cannot be built.
    pub(super) fn revision(&self, revision: &Revision<'_>) -> Result<RecordBatch, WyrdError> {
        let parent = revision.parent_run_id.map(|parent| parent.to_string());
        self.batch::<RunsTable>(1, |name| {
            Ok(Some(match name {
                "run_name" => texts([revision.run_name]),
                "parent_run_id" => texts([parent.as_deref()]),
                "status" => texts([Some(revision.status)]),
                "started_at" => instants([Some(revision.started_at)]),
                "ended_at" => instants([revision.ended_at]),
                "closed_sequence" => Arc::new(Int64Array::from(vec![revision.closed_sequence])),
                "description" => texts([revision.description]),
                "labels" => variants(&[revision.labels])?,
                "source_repository_uid" => texts([revision.source_repository_uid]),
                "source_commit" => texts([revision.source_commit]),
                "source_uri" => texts([revision.source_uri]),
                "source_dirty" => Arc::new(BooleanArray::from(vec![revision.source_dirty])),
                "hardware_enabled" => Arc::new(BooleanArray::from(vec![revision.hardware_enabled])),
                "hardware_limitations" => limitations(revision.hardware_limitations)?,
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
    /// Exact Model context.
    pub model_uid: Option<String>,
    /// Exact Data context.
    pub data_uid: Option<String>,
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

/// What a read currently sees of one Run's recorded history.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct RunHistory {
    /// Fixed parameters by name.
    pub parameters: BTreeMap<String, ParameterValue>,
    /// The latest observation of each metric series.
    pub latest: Vec<RecordedMetric>,
    /// Every Card association, in recording order.
    pub associations: Vec<RecordedAssociation>,
    /// How many metric observations are visible.
    pub metric_rows: i64,
    /// The highest visible revision sequence.
    pub revision: Option<i64>,
}

/// Reads tracking history for one tenant.
pub(super) struct HistoryReader {
    /// Runs each query under the tenant's SYSTEM read authority.
    query: ScheduledQueryCaller,
    /// Longest one query may run.
    budget: Duration,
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
        let tables = [
            RunsTable::NAME,
            ParametersTable::NAME,
            MetricsTable::NAME,
            AssociationsTable::NAME,
        ]
        .map(|name| TableRef::new(BifrostNamespace::Experiments, name));
        let read =
            SystemReadAuthority::resolve(state, tenant, system.map(PrincipalId::new), &tables)
                .await
                .map_err(|error| unavailable(&error))?;
        Ok(Self {
            query: ScheduledQueryCaller::new(
                state.clone(),
                read.into_context(),
                CancellationToken::new(),
            ),
            budget: state.settings.limits.timeout / 2,
        })
    }

    /// Every batch `sql` returns; a table the tenant never wrote reads as
    /// no rows.
    ///
    /// # Errors
    /// Returns the query's own error when it fails.
    async fn rows(&self, sql: String) -> Result<Vec<RecordBatch>, WyrdError> {
        let mut batches = Vec::new();
        let run = self.query.run_with(
            BifrostQueryRequest {
                params: Vec::new(),
                sql,
                deadline_ms: Some(i64::try_from(self.budget.as_millis()).unwrap_or(i64::MAX)),
            },
            |batch| {
                batches.push(batch);
                Ok(())
            },
        );
        match run.await {
            Err(error) if error.code() == TABLE_NOT_FOUND => {}
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        Ok(batches)
    }

    /// The SQL list of `runs`.
    fn run_list(runs: &[Uuid]) -> String {
        runs.iter()
            .map(|run| ObservationWindow::text(&run.to_string()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// What is currently visible of each of `runs`' history; a Run with no
    /// visible row has an empty history.
    ///
    /// # Errors
    /// Returns the query error when a read fails and an internal error when
    /// a row is malformed.
    pub(super) async fn histories(
        &self,
        runs: &[Uuid],
    ) -> Result<HashMap<Uuid, RunHistory>, WyrdError> {
        let mut histories: HashMap<Uuid, RunHistory> = runs
            .iter()
            .map(|run| (*run, RunHistory::default()))
            .collect();
        if runs.is_empty() {
            return Ok(histories);
        }
        let list = Self::run_list(runs);
        // One query context runs one query at a time, so the reads are
        // sequential.
        let (revisions, parameters, counts, latest, associations) = (
            self.rows(format!(
                "SELECT {RUN_ID}, max({RUN_SEQUENCE}) AS {RUN_SEQUENCE} \
                 FROM bifrost.experiments.runs WHERE {RUN_ID} IN ({list}) GROUP BY {RUN_ID}"
            ))
            .await?,
            self.rows(format!(
                "SELECT {RUN_ID}, name, value FROM bifrost.experiments.parameters \
                 WHERE {RUN_ID} IN ({list})"
            ))
            .await?,
            self.rows(format!(
                "SELECT {RUN_ID}, count(*) AS {RUN_SEQUENCE} FROM bifrost.experiments.metrics \
                 WHERE {RUN_ID} IN ({list}) GROUP BY {RUN_ID}"
            ))
            .await?,
            self.rows(Self::latest_sql(&list)).await?,
            self.rows(format!(
                "SELECT {RUN_ID}, card_uid, card_kind, role, context, logical_path, \
                        {RUN_SEQUENCE}, {RECORD_ORDINAL}, {WYRD_INGESTED_AT} \
                 FROM bifrost.experiments.associations WHERE {RUN_ID} IN ({list})"
            ))
            .await?,
        );
        for batch in &revisions {
            for row in 0..batch.num_rows() {
                if let Some(history) = histories.get_mut(&run(batch, row)?) {
                    history.revision = Some(int(batch, RUN_SEQUENCE, row)?);
                }
            }
        }
        for batch in &parameters {
            for row in 0..batch.num_rows() {
                let value = variant_cell_to_json(column(batch, "value")?.as_ref(), row)
                    .map_err(|error| internal(format!("{error:?}")))?;
                let value = serde_json::from_value(value).map_err(internal)?;
                if let Some(history) = histories.get_mut(&run(batch, row)?) {
                    history
                        .parameters
                        .insert(required(batch, "name", row)?, value);
                }
            }
        }
        for batch in &counts {
            for row in 0..batch.num_rows() {
                if let Some(history) = histories.get_mut(&run(batch, row)?) {
                    history.metric_rows = int(batch, RUN_SEQUENCE, row)?;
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
        for batch in &associations {
            for row in 0..batch.num_rows() {
                let recorded = RecordedAssociation {
                    row: AssociationRow {
                        card_uid: required(batch, "card_uid", row)?,
                        card_kind: required(batch, "card_kind", row)?,
                        role: CardRole::parse(&required(batch, "role", row)?)
                            .ok_or_else(|| internal("an association has an unknown role"))?,
                        context: text(batch, "context", row)?,
                        path: text(batch, "logical_path", row)?,
                    },
                    recorded_at: instant(batch, WYRD_INGESTED_AT, row)?,
                    sequence: int(batch, RUN_SEQUENCE, row)?,
                    ordinal: int(batch, RECORD_ORDINAL, row)?,
                };
                if let Some(history) = histories.get_mut(&run(batch, row)?) {
                    history.associations.push(recorded);
                }
            }
        }
        for history in histories.values_mut() {
            history.latest.sort_by(|left, right| {
                (&left.name, &left.model_uid, &left.data_uid).cmp(&(
                    &right.name,
                    &right.model_uid,
                    &right.data_uid,
                ))
            });
            history
                .associations
                .sort_by_key(|association| (association.sequence, association.ordinal));
        }
        Ok(histories)
    }

    /// The query for the latest observation of every metric series of the
    /// Runs in the SQL list `list`.
    ///
    /// A series is one metric name in one exact Model and Data context. Its
    /// latest observation has the largest step, then the latest observation
    /// time, then the last recorded position.
    fn latest_sql(list: &str) -> String {
        format!(
            "SELECT {} FROM (SELECT {}, row_number() OVER (\
                 PARTITION BY {RUN_ID}, name, model_card_uid, data_card_uid \
                 ORDER BY step DESC, observed_at DESC, {RUN_SEQUENCE} DESC, \
                          {RECORD_ORDINAL} DESC) AS series_position \
               FROM bifrost.experiments.metrics WHERE {RUN_ID} IN ({list})) AS ranked \
             WHERE series_position = 1",
            Self::METRIC_COLUMNS,
            Self::METRIC_COLUMNS,
        )
    }

    /// The query for up to `limit` observations of `run`'s metric `name`
    /// in recording order, after the recorded position `after`, narrowed to
    /// the exact Model and Data contexts given.
    fn metric_history_sql(
        run: Uuid,
        name: &str,
        (model_uid, data_uid): (Option<&str>, Option<&str>),
        after: Option<(i64, i64)>,
        limit: usize,
    ) -> String {
        let mut filter = format!(
            "{RUN_ID} = {} AND name = {}",
            ObservationWindow::text(&run.to_string()),
            ObservationWindow::text(name)
        );
        for (column, uid) in [("model_card_uid", model_uid), ("data_card_uid", data_uid)] {
            if let Some(uid) = uid {
                filter = format!("{filter} AND {column} = {}", ObservationWindow::text(uid));
            }
        }
        if let Some((sequence, ordinal)) = after {
            filter = format!(
                "{filter} AND ({RUN_SEQUENCE} > {sequence} OR ({RUN_SEQUENCE} = {sequence} \
                 AND {RECORD_ORDINAL} > {ordinal}))"
            );
        }
        format!(
            "SELECT {} FROM bifrost.experiments.metrics WHERE {filter} \
             ORDER BY {RUN_SEQUENCE}, {RECORD_ORDINAL} LIMIT {limit}",
            Self::METRIC_COLUMNS
        )
    }

    /// Columns of one metric observation, in [`metric`] order.
    const METRIC_COLUMNS: &'static str = "run_id, name, value, step, observed_at, \
         wyrd_ingested_at, model_card_uid, data_card_uid, run_sequence, record_ordinal";

    /// Up to `limit` observations of `run`'s metric `name` in recording
    /// order, after the recorded position `after`, narrowed to the exact
    /// Model and Data contexts given.
    ///
    /// # Errors
    /// Returns the query error when the read fails and an internal error
    /// when a row is malformed.
    pub(super) async fn metric_history(
        &self,
        run: Uuid,
        name: &str,
        (model_uid, data_uid): (Option<&str>, Option<&str>),
        after: Option<(i64, i64)>,
        limit: usize,
    ) -> Result<Vec<RecordedMetric>, WyrdError> {
        let batches = self
            .rows(Self::metric_history_sql(
                run,
                name,
                (model_uid, data_uid),
                after,
                limit,
            ))
            .await?;
        let mut points = Vec::new();
        for batch in &batches {
            for row in 0..batch.num_rows() {
                points.push(metric(batch, row)?);
            }
        }
        points.sort_by_key(|point| (point.sequence, point.ordinal));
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

/// Integer cell `row` of column `name`.
///
/// # Errors
/// Returns an internal error when the cell is null or not a 64-bit integer.
fn int(batch: &RecordBatch, name: &str, row: usize) -> Result<i64, WyrdError> {
    column(batch, name)?
        .as_primitive_opt::<Int64Type>()
        .filter(|values| !values.is_null(row))
        .map(|values| values.value(row))
        .ok_or_else(|| internal(format!("{name} is not an integer")))
}

/// Timestamp cell `row` of column `name`.
///
/// # Errors
/// Returns an internal error when the cell is null or not a microsecond
/// timestamp.
fn instant(batch: &RecordBatch, name: &str, row: usize) -> Result<DateTime<Utc>, WyrdError> {
    column(batch, name)?
        .as_primitive_opt::<TimestampMicrosecondType>()
        .filter(|values| !values.is_null(row))
        .and_then(|values| DateTime::from_timestamp_micros(values.value(row)))
        .ok_or_else(|| internal(format!("{name} is not a timestamp")))
}

/// The Run row `row` of `batch` belongs to.
///
/// # Errors
/// Returns an internal error when the cell is not a Run id.
fn run(batch: &RecordBatch, row: usize) -> Result<Uuid, WyrdError> {
    Uuid::parse_str(&required(batch, RUN_ID, row)?).map_err(internal)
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
        model_uid: text(batch, "model_card_uid", row)?,
        data_uid: text(batch, "data_card_uid", row)?,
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

    use super::*;

    /// Second `second` of the fixture day.
    fn at(second: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + second, 0)
            .single()
            .expect("a valid instant")
    }

    /// One observation to record: metric name, value, step, the second it
    /// was observed, and its exact Model context.
    type Sample<'a> = (&'a str, f64, i64, i64, Option<&'a str>);

    /// The rows operation `sequence` of Run `run` records for `samples`, as
    /// the writer stages them, with the ingest time the catalog adds.
    fn recorded(run: Uuid, sequence: i64, samples: &[Sample<'_>]) -> RecordBatch {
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
            .map(|(metric, (.., observed, model))| MetricRow {
                metric,
                observed_at: at(*observed),
                model_uid: model.map(str::to_owned),
                data_uid: None,
            })
            .collect();
        let staged = Operation {
            run_id: run,
            experiment_uid: "experiment-uid",
            sequence,
        }
        .metrics(&rows)
        .expect("the rows build");
        let mut fields: Vec<Field> = staged
            .schema()
            .fields()
            .iter()
            .map(|field| field.as_ref().clone())
            .collect();
        let mut columns = staged.columns().to_vec();
        let ingested = instants(std::iter::repeat_n(Some(at(sequence)), staged.num_rows()));
        fields.push(Field::new(
            WYRD_INGESTED_AT,
            ingested.data_type().clone(),
            false,
        ));
        columns.push(ingested);
        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("a metrics batch")
    }

    /// The observations `sql` selects from `bifrost.experiments.metrics`
    /// holding `batches`, in the order the query returned them.
    ///
    /// # Panics
    /// Panics when the SQL does not plan or run, or a row does not decode.
    async fn read(sql: &str, batches: Vec<RecordBatch>) -> Vec<RecordedMetric> {
        let schema = batches[0].schema();
        let experiments = Arc::new(MemorySchemaProvider::new());
        experiments
            .register_table(
                MetricsTable::NAME.to_owned(),
                Arc::new(MemTable::try_new(schema, vec![batches]).expect("a table")),
            )
            .expect("the table registers");
        let catalog = Arc::new(MemoryCatalogProvider::new());
        catalog
            .register_schema(MetricsTable::NAMESPACE, experiments)
            .expect("the schema registers");
        let context = SessionContext::new();
        context.register_catalog("bifrost", catalog);
        let answered = context
            .sql(sql)
            .await
            .expect("the projection plans")
            .collect()
            .await
            .expect("the projection runs");
        let mut observations = Vec::new();
        for batch in &answered {
            for row in 0..batch.num_rows() {
                observations.push(metric(batch, row).expect("an observation decodes"));
            }
        }
        observations
    }

    /// The latest observation of a series is its highest step, then its
    /// newest observation, then its last recorded position; a context is its
    /// own series and another Run's rows are not read.
    ///
    /// # Panics
    /// Panics when a series' latest value is another observation's.
    #[tokio::test]
    async fn latest_is_the_highest_step_then_newest_per_series() {
        let (run, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let batches = vec![
            recorded(
                run,
                1,
                &[
                    ("auc", 0.5, 1, 10, None),
                    ("auc", 0.7, 2, 11, Some("model-a")),
                    ("loss", 0.3, 5, 12, None),
                ],
            ),
            // A later operation logs a higher step, an older step again, and
            // the same step twice at one instant.
            recorded(
                run,
                2,
                &[
                    ("auc", 0.9, 2, 20, None),
                    ("auc", 0.6, 1, 21, None),
                    ("loss", 0.2, 5, 12, None),
                    ("loss", 0.1, 5, 12, None),
                ],
            ),
            recorded(run, 3, &[("auc", 0.8, 2, 15, None)]),
            recorded(other, 9, &[("auc", 1.0, 99, 99, None)]),
        ];
        let list = HistoryReader::run_list(&[run]);

        let mut latest: Vec<(String, Option<String>, f64)> =
            read(&HistoryReader::latest_sql(&list), batches)
                .await
                .into_iter()
                .map(|metric| (metric.name, metric.model_uid, metric.value))
                .collect();
        latest.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));

        assert_eq!(
            latest,
            [
                ("auc".to_owned(), None, 0.9),
                ("auc".to_owned(), Some("model-a".to_owned()), 0.7),
                ("loss".to_owned(), None, 0.1),
            ]
        );
    }

    /// A metric's history is every sample in recording order, repeated
    /// samples included, continued after a recorded position, bounded by the
    /// page size, and narrowed to an exact context.
    ///
    /// # Panics
    /// Panics when a page holds other samples or another order.
    #[tokio::test]
    async fn history_pages_in_recording_order_within_a_context() {
        let run = Uuid::from_u128(1);
        let batches = || {
            vec![
                recorded(
                    run,
                    2,
                    &[("auc", 0.9, 2, 20, None), ("auc", 0.9, 2, 20, None)],
                ),
                recorded(
                    run,
                    1,
                    &[
                        ("auc", 0.5, 1, 10, None),
                        ("loss", 0.3, 1, 10, None),
                        ("auc", 0.7, 1, 10, Some("model-a")),
                    ],
                ),
            ]
        };
        let page = async |context, after, limit| -> Vec<(i64, i64, f64)> {
            let sql = HistoryReader::metric_history_sql(run, "auc", (context, None), after, limit);
            read(&sql, batches())
                .await
                .into_iter()
                .map(|metric| (metric.sequence, metric.ordinal, metric.value))
                .collect()
        };

        assert_eq!(
            page(None, None, 10).await,
            [(1, 0, 0.5), (1, 2, 0.7), (2, 0, 0.9), (2, 1, 0.9)]
        );
        assert_eq!(page(None, None, 2).await, [(1, 0, 0.5), (1, 2, 0.7)]);
        assert_eq!(
            page(None, Some((1, 2)), 10).await,
            [(2, 0, 0.9), (2, 1, 0.9)]
        );
        assert_eq!(page(Some("model-a"), None, 10).await, [(1, 2, 0.7)]);
    }
}
