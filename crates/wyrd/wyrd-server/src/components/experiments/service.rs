//! Experiment tracking behavior shared by HTTP and MCP.
//!
//! [`Tracking`] owns every Run operation for one caller. PostgreSQL
//! coordinates writes: a start, a recording batch, or an end is accepted on
//! the Run's coordination row first, under the row's lock, and only then
//! staged to the `bifrost.experiments` tables and awaited. A caller that gets
//! no acknowledgement retries with the same idempotency key, which restages
//! the same rows under the same batch identity, so Scribe keeps them once.
//!
//! Bifrost owns every recorded read. A search, a Run, its metric history and
//! its outputs are what [`HistoryReader`] shows of the five tables, and a
//! recording is complete only when Bifrost shows every row the Run's terminal
//! revision expects. No read consults the coordination row, so a Run is
//! absent from reads until its first revision is visible. Recorded rows
//! carry the readable identity of every exact Card they name, so a read
//! needs no registry lookup.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Instant;

use arrow::array::RecordBatch;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::oneshot;
use uuid::Uuid;
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::namespaces::BifrostNamespace;
use wyrd_runtime::Permission;
use wyrd_semver::VersionRange;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{
    CardAssociation, CardRole, DescriptionChange, EndRunRequest, ExperimentSelector,
    ExperimentSource, HardwareRecording, MetricHistoryQuery, MetricPoint, Page, PageRequest,
    RecordRunRequest, RecordRunResponse, Recording, RunArtifact, RunArtifactsQuery,
    RunCardAssociation, RunFile, RunFilesQuery, RunQuery, RunRecord, RunSort, RunStatus,
    RunSummary, RunTableOutput, SortDirection, StartRunRequest, TableOutputRows,
};
use wyrd_spec::ids::CardName;
use wyrd_spec::metadata::Labels;
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::DeclareCardRequest;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::ids::RunId;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::cards::{get_card_by_ref, get_latest_card_by_range};
use wyrd_sql::queries::experiment_runs::{
    ExperimentRunOperation, ExperimentRunRow, NewExperimentRun, accept_experiment_run_operation,
    experiment_run, register_experiment_run, started_experiment_run,
};
use wyrd_sql::row_types::cards::ParsedCardRow;

use super::history::{
    AssociationFilter, AssociationRow, Completion, FilePage, HistoryOrder, HistoryReader, Interval,
    MetricRow, Operation, OrderBy, RecordedMetric, RecordedRun, Revision, RunHistory, Selection,
    SeriesPredicate, SortKey,
};
use crate::audit;
use crate::components::auth::Caller;
use crate::components::cards::service as cards;
use crate::scribe_outbox::{ScribeTable, ScribeWrite};
use crate::state::{AppState, registry_db_error};
use crate::verification::authority::SystemReadAuthority;

/// A parameter a Run fixed, as its writer validates later values against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FixedParameter {
    /// SHA-256 of the value's canonical JSON.
    digest: String,
    /// Sequence of the operation that fixed it.
    sequence: i64,
}

/// A native table output a Run bound, as its writer accumulates it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BoundOutput {
    /// Resolved Bifrost table identity.
    table_uid: String,
    /// Resolved Bifrost table name.
    table_name: String,
    /// Rows the Run's accepted reports acknowledged.
    rows: i64,
    /// Sequence of the operation that bound it.
    sequence: i64,
}

/// The current state of a Run its coordination row holds: what a revision
/// is written from and what the single writer validates against. It is
/// never a copy of recorded history and no read returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RunState {
    /// Content hash of the start request.
    start_hash: String,
    /// The exact Experiment, with its UID.
    experiment: CardRef,
    /// Display name.
    run_name: Option<String>,
    /// Description.
    description: Option<String>,
    /// Current labels.
    labels: Labels,
    /// Where the producing code came from; its Repository carries its UID.
    source: Option<ExperimentSource>,
    /// The producer's hardware recording state.
    hardware: HardwareRecording,
    /// Fixed parameters by name.
    parameters: BTreeMap<String, FixedParameter>,
    /// Bound native table outputs by logical name.
    #[serde(default)]
    table_outputs: BTreeMap<String, BoundOutput>,
}

/// One registered Run with its state decoded.
#[derive(Debug, Clone)]
struct Run {
    /// The registration row.
    row: ExperimentRunRow,
    /// The decoded current state.
    state: RunState,
    /// The decoded lifecycle status.
    status: RunStatus,
}

impl Run {
    /// Decode `row`.
    ///
    /// # Errors
    /// Returns an internal error when the stored state or status is not
    /// what this server wrote.
    fn decode(row: ExperimentRunRow) -> Result<Self, WyrdError> {
        let state = serde_json::from_value(row.state.clone())
            .map_err(|error| WyrdError::internal(format!("stored Run state: {error}")))?;
        let status = RunStatus::parse(&row.status)
            .ok_or_else(|| WyrdError::internal("stored Run status is unknown"))?;
        Ok(Self { row, state, status })
    }

    /// The Run's public id.
    fn run_id(&self) -> RunId {
        RunId::from_string(self.row.run_id.to_string())
    }

    /// The identity rows of the operation accepted at `sequence` carry.
    fn operation(&self, sequence: i64) -> Operation<'_> {
        Operation {
            run_id: self.row.run_id,
            experiment_uid: &self.row.experiment_card_uid,
            started_at: self.row.started_at,
            sequence,
        }
    }

    /// The Run's current state as one revision.
    ///
    /// The revision of an ended Run carries what its complete history holds,
    /// from the same accepted terminal state every time it is built, so an
    /// end repeated with the same status restages the same totals.
    fn revision(&self) -> Revision {
        let source = self.state.source.as_ref();
        let repository = source.and_then(|source| source.repository.as_ref());
        let count = |rows: usize| i64::try_from(rows).unwrap_or(i64::MAX);
        Revision {
            experiment_name: self.state.experiment.name.to_string(),
            experiment_version: self.state.experiment.version.to_string(),
            run_name: self.state.run_name.clone(),
            parent_run_id: self.row.parent_run_id,
            status: self.status,
            started_at: self.row.started_at,
            ended_at: self.row.ended_at,
            completion: self.row.closed_sequence.map(|closed_sequence| Completion {
                closed_sequence,
                parameters: count(self.state.parameters.len()),
                metric_rows: self.row.metric_rows,
                hardware_rows: self.row.hardware_rows,
                association_rows: self.row.association_rows,
            }),
            description: self.state.description.clone(),
            labels: self.state.labels.clone(),
            source_repository_uid: repository
                .and_then(|repository| repository.uid.as_ref())
                .map(ToString::to_string),
            source_repository_name: repository.map(|repository| repository.name.to_string()),
            source_repository_version: repository.map(|repository| repository.version.to_string()),
            source_commit: source.and_then(|source| source.commit.clone()),
            source_uri: source.and_then(|source| source.uri.clone()),
            source_dirty: source.and_then(|source| source.dirty),
            hardware_enabled: self.state.hardware.enabled,
            hardware_limitations: self.state.hardware.limitations.clone(),
            table_outputs: self
                .state
                .table_outputs
                .iter()
                .map(|(name, output)| RunTableOutput {
                    name: name.clone(),
                    table_uid: output.table_uid.clone(),
                    table_name: output.table_name.clone(),
                    expected_rows: self.row.closed_sequence.map(|_| output.rows),
                })
                .collect(),
        }
    }

    /// The row recording the Run's current state as the revision of
    /// `sequence`.
    ///
    /// # Errors
    /// Returns an internal error when the row cannot be built.
    fn staged(&self, sequence: i64) -> Result<RecordBatch, WyrdError> {
        self.operation(sequence).revision(&self.revision())
    }
}

/// The exact reference of the registered Card `row`, with its UID.
fn card_ref(row: &ParsedCardRow) -> CardRef {
    CardRef {
        kind: row.kind.clone(),
        name: row.name.clone(),
        version: row.version.clone(),
        uid: Some(row.card_uid.clone()),
    }
}

/// The exact reference a recorded row names by readable identity and UID.
///
/// # Errors
/// Returns an internal error when the recorded identity is malformed.
fn exact(kind: CardKind, name: &str, version: &str, uid: &str) -> Result<CardRef, WyrdError> {
    let malformed = || WyrdError::internal("a recorded Card identity is malformed");
    Ok(CardRef {
        kind,
        name: name.parse().map_err(|_| malformed())?,
        version: version.parse().map_err(|_| malformed())?,
        uid: Some(uid.parse().map_err(|_| malformed())?),
    })
}

/// `metric` as a public point.
fn point(metric: &RecordedMetric) -> MetricPoint {
    MetricPoint {
        name: metric.name.clone(),
        value: metric.value,
        step: metric.step,
        timestamp: metric.observed_at,
        recorded_at: metric.recorded_at,
    }
}

impl AssociationRow {
    /// The exact Card this association names.
    ///
    /// # Errors
    /// Returns an internal error when the recorded identity is malformed.
    fn card(&self) -> Result<CardRef, WyrdError> {
        let kind = CardKind::from_wire_name(&self.card_kind)
            .ok_or_else(|| WyrdError::internal("a recorded Card kind is unknown"))?;
        exact(
            kind,
            &self.card_name,
            &self.card_version,
            &self.associated_card_uid,
        )
    }
}

/// SHA-256 of `value`'s JSON, as hex: the content identity of one request.
///
/// # Errors
/// Returns an internal error when the value does not serialize.
fn digest(value: &impl Serialize) -> Result<String, WyrdError> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| WyrdError::internal(format!("request hash: {error}")))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

/// `run_id` as the UUID Runs are registered under.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` when it is not a UUID, since
/// no Run has such an id.
fn run_uuid(run_id: &RunId) -> Result<Uuid, WyrdError> {
    Uuid::parse_str(run_id.as_str())
        .map_err(|_| WyrdError::experiment_run_not_found(run_id.as_str()))
}

/// Whether a recording Bifrost shows `complete` is complete or pending.
const fn recording(complete: bool) -> Recording {
    if complete {
        Recording::Complete
    } else {
        Recording::Pending
    }
}

/// The refusal of a write or resume of the ended Run `run`.
fn closed(run: &Run) -> WyrdError {
    WyrdError::ExperimentRunClosed {
        message: format!("the Run ended {}; start a new Run", run.row.status),
        details: serde_json::json!({ "run_id": run.row.run_id, "status": run.row.status }),
    }
}

/// The refusal of an idempotency key reused with other content.
fn request_conflict(key: Uuid) -> WyrdError {
    WyrdError::ExperimentRequestConflict {
        message: "the idempotency key was already used with different content".to_owned(),
        details: serde_json::json!({ "idempotency_key": key }),
    }
}

/// An opaque page cursor holding `position`.
///
/// # Errors
/// Returns an internal error when the position does not serialize.
fn cursor(position: &impl Serialize) -> Result<String, WyrdError> {
    let bytes = serde_json::to_vec(position)
        .map_err(|error| WyrdError::internal(format!("page cursor: {error}")))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// The position the page cursor `cursor` holds.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the cursor was not
/// returned by this read.
fn position<T: serde::de::DeserializeOwned>(cursor: &str) -> Result<T, WyrdError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| {
            WyrdError::experiment_invalid_input("cursor", "is not a cursor this read returned")
        })
}

/// Where a Run file page ended: the listing it belongs to and its last
/// file's order key.
#[derive(Debug, Serialize, Deserialize)]
struct FilePosition {
    /// Content hash of the Run, search, path prefix, and content-type
    /// prefix the listing read.
    query: String,
    /// Run-relative path of the previous page's last file.
    path: String,
    /// Output path of the previous page's last file.
    output_path: String,
}

/// Where a search page ended: the query it belongs to and the sorted value
/// and Run of its last item.
#[derive(Debug, Serialize, Deserialize)]
struct SearchPosition {
    /// Content hash of the query without its paging.
    query: String,
    /// The exact Experiment version the first page selected, when the query
    /// names an Experiment.
    experiment: Option<String>,
    /// Sorted value of the previous page's last Run, at its exact
    /// precision; absent when it has none.
    value: Option<SortKey>,
    /// Last Run of the previous page.
    after: Uuid,
}

/// Where a metric history page ended: the read it belongs to and the order
/// keys of its last observation.
#[derive(Debug, Serialize, Deserialize)]
struct HistoryPosition {
    /// Content hash of the Run, metric and query without its paging.
    query: String,
    /// The order keys of the previous page's last observation.
    after: [i64; 4],
}

/// Experiment tracking for one caller.
pub struct Tracking<'a> {
    /// Process state: the registry, the Scribe outbox, and the query plane.
    state: &'a AppState,
    /// The authenticated caller every operation is authorized and recorded
    /// for.
    caller: &'a Caller,
}

impl<'a> Tracking<'a> {
    /// Tracking for `caller` through `state`.
    #[must_use]
    pub const fn new(state: &'a AppState, caller: &'a Caller) -> Self {
        Self { state, caller }
    }

    /// Authorize and audit `required` for `operation` on `resource`.
    ///
    /// # Errors
    /// Returns the permission denial.
    fn authorize(
        &self,
        required: &Permission,
        operation: &str,
        resource: &str,
    ) -> Result<(), WyrdError> {
        audit::authorize(self.state, self.caller, required, operation, resource)
    }

    /// A transaction in the caller's tenant.
    ///
    /// # Errors
    /// Returns registry unavailability.
    async fn conn(&self) -> Result<TenantConn<'a>, WyrdError> {
        self.state
            .registry_tenant_conn(self.caller.data_tenant_id)
            .await
    }

    /// The registered Run `run_id`, locked for the transaction when
    /// `for_update`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` when the tenant has no
    /// such Run, and registry errors.
    async fn load(
        conn: &mut TenantConn<'_>,
        run_id: &RunId,
        for_update: bool,
    ) -> Result<Run, WyrdError> {
        let row = experiment_run(conn, run_uuid(run_id)?, for_update)
            .await
            .map_err(registry_db_error)?
            .ok_or_else(|| WyrdError::experiment_run_not_found(run_id.as_str()))?;
        Run::decode(row)
    }

    /// The registered Card at the exact reference `card`, which must be of
    /// `kind` when one is required, after the caller's read of it is
    /// authorized and audited as `operation`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming `field` for a
    /// Card of another kind or a UID that is another Card's, the permission
    /// denial, and registry errors including not-found.
    async fn linked(
        &self,
        conn: &mut TenantConn<'_>,
        (field, card): (&str, &CardRef),
        kind: Option<CardKind>,
        operation: &str,
    ) -> Result<ParsedCardRow, WyrdError> {
        if kind.is_some_and(|kind| kind != card.kind) {
            return Err(WyrdError::experiment_invalid_input(
                field,
                format!("is a {} Card", card.kind.wire_name()),
            ));
        }
        let row = get_card_by_ref(conn, card.kind.clone(), &card.name, &card.version).await?;
        if row.card_blob_uri.is_none() {
            return Err(WyrdError::registry_card_not_found(
                "Card is not available until its immutable blob is active",
            ));
        }
        if card.uid.as_ref().is_some_and(|uid| uid != &row.card_uid) {
            return Err(WyrdError::experiment_invalid_input(
                field,
                "its UID is not the UID of the Card at that reference",
            ));
        }
        self.authorize(
            &Permission::card_read(),
            operation,
            &format!("card:{}", row.card_uid),
        )?;
        Ok(row)
    }

    /// The exact Experiment `selector` names for a start keyed `key`: an
    /// exact reference as given, or the latest Active version of a name,
    /// declared through ordinary Card declaration when the name has none.
    ///
    /// # Errors
    /// Returns the errors of [`Self::linked`] for an exact reference, and
    /// the declaration's errors when a missing name cannot be declared.
    async fn experiment(
        &self,
        selector: &ExperimentSelector,
        key: Uuid,
    ) -> Result<CardRef, WyrdError> {
        let name = match selector {
            ExperimentSelector::Exact(card) => {
                let mut conn = self.conn().await?;
                let row = self
                    .linked(
                        &mut conn,
                        ("experiment", card),
                        Some(CardKind::Experiment),
                        "experiment.run.start",
                    )
                    .await?;
                return Ok(card_ref(&row));
            }
            ExperimentSelector::Name(name) => name,
        };
        if let Some(latest) = self.latest(name).await? {
            return Ok(latest);
        }
        let request: DeclareCardRequest = serde_json::from_value(serde_json::json!({
            "submissions": [{
                "apiVersion": "wyrd/v1",
                "kind": "Experiment",
                "metadata": { "name": name },
                "spec": {},
                "artifacts": [],
            }],
        }))
        .map_err(|error| WyrdError::internal(format!("Experiment declaration: {error}")))?;
        let declaration = format!("experiment-run-start-{key}");
        let declared = cards::declare_card(self.state, self.caller, &declaration, request).await?;
        let uid = declared
            .root
            .uid
            .ok_or_else(|| WyrdError::internal("a declared Experiment has a UID"))?;
        let outcome = cards::complete_card(self.state, self.caller, &uid, &declaration).await?;
        Ok(outcome.card_ref)
    }

    /// The latest Active Experiment named `name`, if the tenant has one.
    ///
    /// # Errors
    /// Returns registry errors other than not-found.
    async fn latest(&self, name: &CardName) -> Result<Option<CardRef>, WyrdError> {
        let mut conn = self.conn().await?;
        let range = VersionRange::default();
        match get_latest_card_by_range(&mut conn, CardKind::Experiment, name, &range).await {
            Ok(row) => Ok(Some(card_ref(&row))),
            Err(WyrdError::RegistryCardNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Stage `writes`, the rows the operation `sequence` of `run` records,
    /// and wait for each table's own Scribe acknowledgement.
    ///
    /// Each table's rows are one batch whose identity the Run and sequence
    /// derive, so staging an accepted operation again changes nothing.
    ///
    /// # Errors
    /// Returns `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` when a batch gets
    /// no reserved slot or no acknowledgement within half the request
    /// timeout; the caller retries the same request.
    async fn stage(
        &self,
        run: &Run,
        sequence: i64,
        writes: Vec<(ScribeTable, RecordBatch)>,
    ) -> Result<(), WyrdError> {
        let unavailable = |table: ScribeTable| {
            WyrdError::from(BifrostError::WriterUnavailable {
                table: table.fqn().to_owned(),
            })
        };
        let mut identity = Sha256::new();
        identity.update(run.row.run_id.as_bytes());
        identity.update(sequence.to_le_bytes());
        let identity: [u8; 32] = identity.finalize().into();
        let mut batch = [0_u8; 16];
        batch.copy_from_slice(&identity[..16]);
        let batch = Uuid::from_bytes(batch);

        let outbox = self.state.bifrost.scribe_outbox();
        let deadline = Instant::now() + self.state.settings.limits.timeout / 2;
        let mut acks = Vec::with_capacity(writes.len());
        for (table, rows) in writes {
            if rows.num_rows() == 0 {
                continue;
            }
            let slot = outbox.reserve_until(1, deadline).await.map_err(|full| {
                tracing::warn!(
                    admitted = full.admitted,
                    limit = full.limit,
                    "an experiment record got no reserved slot"
                );
                unavailable(table)
            })?;
            let (sender, ack) = oneshot::channel();
            slot.stage(
                self.caller.data_tenant_id,
                ScribeWrite::FencedRows {
                    table,
                    batch,
                    rows,
                    attribution: self.caller.attribution(),
                    acked: Mutex::new(Some(sender)),
                },
            );
            acks.push(ack);
        }
        let acked =
            tokio::time::timeout_at(deadline.into(), futures_util::future::try_join_all(acks));
        match acked.await {
            Ok(Ok(_)) => Ok(()),
            outcome => {
                tracing::warn!(
                    run_id = %run.row.run_id,
                    sequence,
                    timed_out = outcome.is_err(),
                    "an experiment record was not acknowledged"
                );
                Err(unavailable(ScribeTable::ExperimentRuns))
            }
        }
    }

    /// The public summary of `run` with `history`, its exact Cards named by
    /// the readable identity its revision recorded.
    ///
    /// # Errors
    /// Returns an internal error when a recorded identity is malformed.
    fn summarize(run: &RecordedRun, history: &RunHistory) -> Result<RunSummary, WyrdError> {
        let revision = &run.revision;
        let repository = match (
            &revision.source_repository_uid,
            &revision.source_repository_name,
            &revision.source_repository_version,
        ) {
            (Some(uid), Some(name), Some(version)) => {
                Some(exact(CardKind::Repository, name, version, uid)?)
            }
            _ => None,
        };
        let source = ExperimentSource {
            repository,
            commit: revision.source_commit.clone(),
            uri: revision.source_uri.clone(),
            dirty: revision.source_dirty,
        };
        Ok(RunSummary {
            run_id: RunId::from_string(run.run_id.to_string()),
            experiment_ref: exact(
                CardKind::Experiment,
                &revision.experiment_name,
                &revision.experiment_version,
                &run.experiment_uid,
            )?,
            run_name: revision.run_name.clone(),
            parent_run_id: revision
                .parent_run_id
                .map(|parent| RunId::from_string(parent.to_string())),
            status: revision.status,
            started_at: revision.started_at,
            ended_at: revision.ended_at,
            description: revision.description.clone(),
            labels: revision.labels.clone(),
            parameters: history.parameters.clone(),
            metrics: history.latest.iter().map(point).collect(),
            source: (source != ExperimentSource::default()).then_some(source),
            recording: recording(run.complete),
        })
    }

    /// The summary a write of `run` answers with: the state its
    /// coordination accepted, with what Bifrost already shows of its
    /// history. It claims a complete recording only when Bifrost shows one.
    ///
    /// # Errors
    /// Returns the errors of [`HistoryReader::open`] and its reads.
    async fn acknowledged(&self, run: &Run) -> Result<RunSummary, WyrdError> {
        let reader = HistoryReader::open(self.state, self.caller.data_tenant_id).await?;
        let id = [run.row.run_id];
        let complete = reader
            .recorded(&id)
            .await?
            .first()
            .is_some_and(|recorded| recorded.complete);
        let history = reader
            .histories(&id, Interval::default())
            .await?
            .remove(&run.row.run_id)
            .unwrap_or_default();
        Self::accepted(run, &history, complete)
    }

    /// The summary of the state `run`'s coordination accepted, with
    /// `history`.
    ///
    /// # Errors
    /// Returns an internal error when the accepted state is malformed.
    fn accepted(run: &Run, history: &RunHistory, complete: bool) -> Result<RunSummary, WyrdError> {
        let accepted = RecordedRun {
            run_id: run.row.run_id,
            experiment_uid: run.row.experiment_card_uid.clone(),
            revision: run.revision(),
            complete,
        };
        Self::summarize(&accepted, history)
    }

    /// Start one fresh Run in the Experiment `request` selects.
    ///
    /// A repeated start with the same key returns the Run the first one
    /// registered.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid request or
    /// a parent in another Experiment, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`
    /// for a missing parent, `WYRD_EXPERIMENT_409_RUN_CLOSED` for an ended
    /// parent, `WYRD_EXPERIMENT_409_REQUEST_CONFLICT` for a reused key with
    /// other content, the permission denial, registry errors, and the
    /// retryable errors of [`Self::stage`].
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.start"))]
    pub async fn start(&self, request: &StartRunRequest) -> Result<RunSummary, WyrdError> {
        request.validate()?;
        self.authorize(
            &Permission::card_write(),
            "experiment.run.start",
            "experiments",
        )?;
        let hash = digest(request)?;
        let key = request.idempotency_key;

        let mut conn = self.conn().await?;
        let started = started_experiment_run(&mut conn, key)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        if let Some(row) = started {
            let run = Run::decode(row)?;
            if run.state.start_hash != hash {
                return Err(request_conflict(key));
            }
            // Only a Run nothing was recorded on is still its first revision.
            if run.row.run_sequence == 0 {
                let revision = run.staged(0)?;
                self.stage(&run, 0, vec![(ScribeTable::ExperimentRuns, revision)])
                    .await?;
            }
            return self.acknowledged(&run).await;
        }

        let experiment = self.experiment(&request.experiment, key).await?;
        let experiment_uid = experiment
            .uid
            .as_ref()
            .ok_or_else(|| WyrdError::internal("a resolved Experiment has a UID"))?
            .to_string();
        let mut conn = self.conn().await?;
        let mut source = request.source.clone();
        if let Some(repository) = source
            .as_mut()
            .and_then(|source| source.repository.as_mut())
        {
            let row = self
                .linked(
                    &mut conn,
                    ("source.repository", repository),
                    Some(CardKind::Repository),
                    "experiment.run.start",
                )
                .await?;
            *repository = card_ref(&row);
        }
        let parent = match &request.parent_run_id {
            Some(parent) => {
                let parent = Self::load(&mut conn, parent, false).await?;
                if parent.status.is_terminal() {
                    return Err(closed(&parent));
                }
                if parent.row.experiment_card_uid != experiment_uid {
                    return Err(WyrdError::experiment_invalid_input(
                        "parent_run_id",
                        "the parent Run belongs to another Experiment version",
                    ));
                }
                Some(parent.row.run_id)
            }
            None => None,
        };
        let state = RunState {
            start_hash: hash,
            experiment,
            run_name: request.run_name.clone(),
            description: request.description.clone(),
            labels: request.labels.clone(),
            source,
            hardware: HardwareRecording::default(),
            parameters: BTreeMap::new(),
            table_outputs: BTreeMap::new(),
        };
        let stored = serde_json::to_value(&state)
            .map_err(|error| WyrdError::internal(format!("Run state: {error}")))?;
        let (row, _) = register_experiment_run(
            &mut conn,
            NewExperimentRun {
                run_id: Uuid::now_v7(),
                start_key: key,
                start_hash: &state.start_hash,
                experiment_card_uid: &experiment_uid,
                parent_run_id: parent,
                state: &stored,
            },
        )
        .await
        .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        let run = Run::decode(row)?;
        if run.state.start_hash != state.start_hash {
            return Err(request_conflict(key));
        }
        let revision = run.staged(0)?;
        self.stage(&run, 0, vec![(ScribeTable::ExperimentRuns, revision)])
            .await?;
        Self::accepted(&run, &RunHistory::default(), false)
    }

    /// Continue the unfinished Run `run_id`: the next writer of a Run whose
    /// previous writer stopped.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown Run,
    /// `WYRD_EXPERIMENT_409_RUN_CLOSED` for an ended one, the permission
    /// denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.resume", %run_id))]
    pub async fn resume(&self, run_id: &RunId) -> Result<RunSummary, WyrdError> {
        self.authorize(
            &Permission::card_write(),
            "experiment.run.resume",
            &format!("run:{run_id}"),
        )?;
        let mut conn = self.conn().await?;
        let run = Self::load(&mut conn, run_id, false).await?;
        conn.commit().await.map_err(registry_db_error)?;
        if run.status.is_terminal() {
            return Err(closed(&run));
        }
        self.acknowledged(&run).await
    }

    /// Record one batch on the running Run `run_id`.
    ///
    /// The batch is accepted as a whole or not at all. Repeating it with
    /// the same key and content records nothing twice.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid batch;
    /// `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`;
    /// `WYRD_EXPERIMENT_409_RUN_CLOSED` once the Run ended;
    /// `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` for another value of a fixed
    /// parameter; `WYRD_EXPERIMENT_409_REQUEST_CONFLICT` for a reused key
    /// with other content; the permission denial; registry errors; and the
    /// retryable errors of [`Self::stage`].
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.record", %run_id))]
    pub async fn record(
        &self,
        run_id: &RunId,
        request: &RecordRunRequest,
    ) -> Result<RecordRunResponse, WyrdError> {
        request.validate()?;
        self.authorize(
            &Permission::card_write(),
            "experiment.run.record",
            &format!("run:{run_id}"),
        )?;
        let hash = digest(request)?;
        let mut conn = self.conn().await?;
        let run = Self::load(&mut conn, run_id, true).await?;
        let replay = run.row.last_request_key == request.idempotency_key;
        if replay && run.row.last_request_hash != hash {
            return Err(request_conflict(request.idempotency_key));
        }
        if !replay && run.status.is_terminal() {
            return Err(closed(&run));
        }
        let associations = self.associations(&mut conn, &request.associations).await?;
        if !replay {
            for output in &request.table_outputs {
                if !run.state.table_outputs.contains_key(&output.name) {
                    self.registered_output(output).await?;
                }
            }
        }
        let run = if replay {
            run
        } else {
            let state = Self::recorded(&run, request)?;
            let stored = serde_json::to_value(&state)
                .map_err(|error| WyrdError::internal(format!("Run state: {error}")))?;
            let count = |rows: usize| i64::try_from(rows).unwrap_or(i64::MAX);
            let row = accept_experiment_run_operation(
                &mut conn,
                run.row.run_id,
                ExperimentRunOperation {
                    key: request.idempotency_key,
                    hash: &hash,
                    state: &stored,
                    metric_rows: count(request.metrics.len()),
                    hardware_rows: count(request.hardware_measurements.len()),
                    association_rows: count(associations.len()),
                    ended: None,
                },
            )
            .await
            .map_err(registry_db_error)?
            .ok_or_else(|| closed(&run))?;
            Run::decode(row)?
        };
        conn.commit().await.map_err(registry_db_error)?;

        let sequence = run.row.run_sequence;
        let operation = run.operation(sequence);
        let metrics = request
            .metrics
            .iter()
            .map(|metric| {
                Ok(MetricRow {
                    metric,
                    observed_at: metric.timestamp().ok_or_else(|| {
                        WyrdError::experiment_invalid_input("metrics", "a metric has no timestamp")
                    })?,
                })
            })
            .collect::<Result<Vec<_>, WyrdError>>()?;
        let parameters: Vec<_> = request
            .parameters
            .iter()
            .filter(|parameter| {
                run.state
                    .parameters
                    .get(parameter.name())
                    .is_some_and(|fixed| fixed.sequence == sequence)
            })
            .collect();
        let mut writes = vec![
            (
                ScribeTable::ExperimentParameters,
                operation.parameters(&parameters)?,
            ),
            (
                ScribeTable::ExperimentAssociations,
                operation.associations(&associations)?,
            ),
            (ScribeTable::ExperimentMetrics, operation.metrics(&metrics)?),
            (
                ScribeTable::ExperimentHardware,
                operation.hardware(&request.hardware_measurements)?,
            ),
        ];
        let bound = request.table_outputs.iter().any(|output| {
            run.state
                .table_outputs
                .get(&output.name)
                .is_some_and(|bound| bound.sequence == sequence)
        });
        if bound
            || !request.labels.is_empty()
            || !request.description.is_keep()
            || request.hardware.is_some()
        {
            writes.push((ScribeTable::ExperimentRuns, run.staged(sequence)?));
        }
        self.stage(&run, sequence, writes).await?;
        Ok(RecordRunResponse {
            run_id: run.run_id(),
            sequence,
        })
    }

    /// Check that `output` names a table the tenant registered under that
    /// identity, before a Run binds it.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a name outside
    /// `bifrost.datasets`, an unregistered table, or another table's
    /// identity, and `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` when the
    /// catalog cannot be read, so the caller retries.
    async fn registered_output(&self, output: &TableOutputRows) -> Result<(), WyrdError> {
        let refused = || {
            WyrdError::experiment_invalid_input(
                "table_outputs.table_uid",
                format!(
                    "output {} names no table the tenant registered as {} with that identity",
                    output.name, output.table_name
                ),
            )
        };
        let table = TableRef::parse_fqn(&output.table_name)
            .filter(|table| table.namespace == BifrostNamespace::Datasets)
            .ok_or_else(refused)?;
        let registered =
            SystemReadAuthority::table_uid(self.state, self.caller.data_tenant_id, &table)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "an output binding cannot be checked");
                    WyrdError::from(BifrostError::WriterUnavailable {
                        table: output.table_name.clone(),
                    })
                })?;
        match registered {
            Some(uid) if Uuid::parse_str(&output.table_uid).ok() == Some(uid) => Ok(()),
            _ => Err(refused()),
        }
    }

    /// The exact Cards `associations` link, each read-authorized.
    ///
    /// # Errors
    /// Returns the errors of [`Self::linked`].
    async fn associations(
        &self,
        conn: &mut TenantConn<'_>,
        associations: &[CardAssociation],
    ) -> Result<Vec<AssociationRow>, WyrdError> {
        let mut rows = Vec::with_capacity(associations.len());
        for association in associations {
            let card = self
                .linked(
                    conn,
                    ("associations.card", &association.card),
                    None,
                    "experiment.run.link",
                )
                .await?;
            rows.push(AssociationRow {
                associated_card_uid: card.card_uid.to_string(),
                card_kind: card.kind.wire_name().to_owned(),
                card_name: card.name.to_string(),
                card_version: card.version.to_string(),
                role: association.role,
                context: association.context.clone(),
                path: association.path.clone(),
            });
        }
        Ok(rows)
    }

    /// `run`'s state after it accepts `request`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` for another value of
    /// a fixed parameter.
    fn recorded(run: &Run, request: &RecordRunRequest) -> Result<RunState, WyrdError> {
        let mut state = run.state.clone();
        let sequence = run.row.run_sequence + 1;
        for parameter in &request.parameters {
            let fixed = FixedParameter {
                digest: digest(parameter.value())?,
                sequence,
            };
            match state.parameters.get(parameter.name()) {
                Some(existing) if existing.digest != fixed.digest => {
                    return Err(WyrdError::ExperimentParameterConflict {
                        message: format!(
                            "parameter {} is fixed for this Run with another value; changed \
                             parameters belong to a new Run",
                            parameter.name()
                        ),
                        details: serde_json::json!({ "name": parameter.name() }),
                    });
                }
                Some(_) => {}
                None => {
                    state.parameters.insert(parameter.name().to_owned(), fixed);
                }
            }
        }
        state.labels.extend(request.labels.clone());
        match &request.description {
            DescriptionChange::Keep => {}
            DescriptionChange::Clear => state.description = None,
            DescriptionChange::Set(description) => state.description = Some(description.clone()),
        }
        if let Some(hardware) = &request.hardware {
            state.hardware = hardware.clone();
        }
        for output in &request.table_outputs {
            let bound = state
                .table_outputs
                .entry(output.name.clone())
                .or_insert_with(|| BoundOutput {
                    table_uid: output.table_uid.clone(),
                    table_name: output.table_name.clone(),
                    rows: 0,
                    sequence,
                });
            if bound.table_uid != output.table_uid || bound.table_name != output.table_name {
                return Err(WyrdError::experiment_invalid_input(
                    "table_outputs.table_uid",
                    format!("output {} is bound to another table", output.name),
                ));
            }
            bound.rows = bound.rows.saturating_add(output.rows);
        }
        Ok(state)
    }

    /// End the Run `run_id` with the terminal status `request` names.
    ///
    /// Ending an ended Run with the same status again is accepted and
    /// changes nothing.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a non-terminal
    /// status, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`,
    /// `WYRD_EXPERIMENT_409_STATUS_CONFLICT` when the Run ended with another
    /// status, the permission denial, registry errors, and the retryable
    /// errors of [`Self::stage`].
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.end", %run_id))]
    pub async fn end(
        &self,
        run_id: &RunId,
        request: &EndRunRequest,
    ) -> Result<RunSummary, WyrdError> {
        request.validate()?;
        self.authorize(
            &Permission::card_write(),
            "experiment.run.end",
            &format!("run:{run_id}"),
        )?;
        let mut conn = self.conn().await?;
        let run = Self::load(&mut conn, run_id, true).await?;
        let run = if run.status.is_terminal() {
            if run.status != request.status {
                return Err(WyrdError::ExperimentStatusConflict {
                    message: format!("the Run already ended {}", run.row.status),
                    details: serde_json::json!({
                        "run_id": run.row.run_id,
                        "status": run.row.status,
                    }),
                });
            }
            run
        } else {
            let row = accept_experiment_run_operation(
                &mut conn,
                run.row.run_id,
                ExperimentRunOperation {
                    key: request.idempotency_key,
                    hash: &digest(request)?,
                    state: &run.row.state,
                    metric_rows: 0,
                    hardware_rows: 0,
                    association_rows: 0,
                    ended: Some(request.status.as_str()),
                },
            )
            .await
            .map_err(registry_db_error)?
            .ok_or_else(|| closed(&run))?;
            Run::decode(row)?
        };
        conn.commit().await.map_err(registry_db_error)?;
        let sequence = run.row.run_sequence;
        let revision = run.staged(sequence)?;
        self.stage(
            &run,
            sequence,
            vec![(ScribeTable::ExperimentRuns, revision)],
        )
        .await?;
        self.acknowledged(&run).await
    }

    /// Read the Run `run_id` with its associated Cards and hardware state,
    /// as Bifrost shows them; pending when any query of the read ran without
    /// one of its sources.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`, also for a Run whose
    /// first revision is not visible yet, the permission denial, and read
    /// errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.read", %run_id))]
    pub async fn get(&self, run_id: &RunId) -> Result<RunRecord, WyrdError> {
        let (reader, run) = self.read(run_id, "experiment.run.read").await?;
        let history = reader
            .histories(&[run.run_id], Interval::default())
            .await?
            .remove(&run.run_id)
            .unwrap_or_default();
        let associations = reader.associations(run.run_id).await?;
        let measurements = reader.hardware_measurements(run.run_id).await?;
        // A hydrating query that ran without one of its sources leaves the
        // recording it shows unproven, whatever the completeness query read.
        let mut run = run;
        run.complete &= !reader.degraded();
        let summary = Self::summarize(&run, &history)?;
        let mut cards = Vec::with_capacity(associations.len());
        for association in associations {
            let card = association.row.card()?;
            let association = RunCardAssociation {
                card,
                role: association.row.role,
                context: association.row.context,
            };
            if !cards.contains(&association) {
                cards.push(association);
            }
        }
        Ok(RunRecord {
            summary,
            cards,
            hardware: HardwareRecording {
                enabled: run.revision.hardware_enabled,
                measurements,
                limitations: run.revision.hardware_limitations,
            },
            table_outputs: run.revision.table_outputs,
        })
    }

    /// The Run `run_id` as Bifrost shows it and the reader that read it,
    /// after the caller's read is authorized and audited as `operation`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` when Bifrost shows no
    /// revision of the Run, `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` when
    /// it shows none because the query ran without one of its sources, the
    /// permission denial, and read errors.
    async fn read(
        &self,
        run_id: &RunId,
        operation: &str,
    ) -> Result<(HistoryReader, RecordedRun), WyrdError> {
        self.authorize(
            &Permission::card_read(),
            operation,
            &format!("run:{run_id}"),
        )?;
        let run = run_uuid(run_id)?;
        let reader = HistoryReader::open(self.state, self.caller.data_tenant_id).await?;
        let recorded = reader.recorded(&[run]).await?.pop().ok_or_else(|| {
            if reader.degraded() {
                BifrostError::QueryVisibilityUnavailable.into()
            } else {
                WyrdError::experiment_run_not_found(run_id.as_str())
            }
        })?;
        Ok((reader, recorded))
    }

    /// The UID of the Card at the exact reference `card`, `None` when the
    /// tenant has no such Card or the reference carries the UID of another
    /// one, so a filter naming it matches nothing.
    ///
    /// # Errors
    /// Returns registry errors other than not-found.
    async fn uid(conn: &mut TenantConn<'_>, card: &CardRef) -> Result<Option<String>, WyrdError> {
        match get_card_by_ref(conn, card.kind.clone(), &card.name, &card.version).await {
            Ok(row) => Ok(card
                .uid
                .as_ref()
                .is_none_or(|uid| uid == &row.card_uid)
                .then(|| row.card_uid.to_string())),
            Err(WyrdError::RegistryCardNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Search the tenant's recorded Runs: every filter of `query` must
    /// hold, the order is the query's explicit sort or latest finished
    /// first, and pages are continued by the cursor the previous page
    /// returned.
    ///
    /// The registry resolves the exact Cards the query names; Bifrost alone
    /// selects, filters, orders and pages the Runs, over the whole recorded
    /// history. A cursor continues the exact Experiment version its first
    /// page selected, after the sorted value and Run its page ended at, in
    /// whatever the Runs currently record.
    ///
    /// A Run any query of the search read without one of its sources is
    /// pending, and a search for complete recordings only is then refused.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid query or a
    /// cursor of another query, `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE`
    /// when a complete-only search ran a query without one of its sources,
    /// the permission denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.search"))]
    pub async fn search(&self, query: &RunQuery) -> Result<Page<RunSummary>, WyrdError> {
        query.validate()?;
        self.authorize(
            &Permission::card_read(),
            "experiment.run.search",
            "experiments",
        )?;
        let size = PageRequest {
            cursor: None,
            limit: query.limit,
        }
        .page_size()?;
        let identity = digest(&RunQuery {
            cursor: None,
            limit: None,
            ..query.clone()
        })?;
        let after = match &query.cursor {
            Some(cursor) => {
                let position: SearchPosition = position(cursor)?;
                if position.query != identity {
                    return Err(WyrdError::experiment_invalid_input(
                        "cursor",
                        "belongs to another query",
                    ));
                }
                Some(position)
            }
            None => None,
        };
        let empty = Page {
            items: Vec::new(),
            next_cursor: None,
            recording: Recording::Complete,
        };

        // Resolve every Card the query names once; one that does not exist
        // matches no Run.
        let mut conn = self.conn().await?;
        // A continued search keeps the exact Experiment its first page
        // selected, whatever the name selects by now.
        let experiment = match &query.experiment {
            None => None,
            Some(_) if after.is_some() => after
                .as_ref()
                .and_then(|position| position.experiment.clone()),
            Some(ExperimentSelector::Exact(card)) => match Self::uid(&mut conn, card).await? {
                Some(uid) => Some(uid),
                None => return Ok(empty),
            },
            Some(ExperimentSelector::Name(name)) => {
                let range = VersionRange::default();
                match get_latest_card_by_range(&mut conn, CardKind::Experiment, name, &range).await
                {
                    Ok(row) => Some(row.card_uid.to_string()),
                    Err(WyrdError::RegistryCardNotFound { .. }) => return Ok(empty),
                    Err(error) => return Err(error),
                }
            }
        };
        let mut named: HashMap<String, String> = HashMap::new();
        let mut cards: Vec<&CardRef> = query.cards.iter().map(|filter| &filter.card).collect();
        cards.extend(query.source.iter().map(|source| &source.repository));
        for card in cards {
            match Self::uid(&mut conn, card).await? {
                Some(uid) => named.insert(card.to_string(), uid),
                None => return Ok(empty),
            };
        }
        conn.commit().await.map_err(registry_db_error)?;
        let parent = query.parent_run_id.as_ref().map(run_uuid).transpose();
        let Ok(parent) = parent else {
            return Ok(empty);
        };
        // An id no Run can have selects nothing; only the others may match.
        let run_ids: Vec<Uuid> = query
            .run_ids
            .iter()
            .filter_map(|run_id| run_uuid(run_id).ok())
            .collect();
        if run_ids.is_empty() && !query.run_ids.is_empty() {
            return Ok(empty);
        }
        let observed = Interval {
            from: query.metric_observed_from,
            before: query.metric_observed_before,
        };

        // Every Card above resolved, so each has a UID here.
        let uid = |card: &CardRef| named.get(&card.to_string()).map(String::as_str);
        // Unless the query orders otherwise, the latest finished Run is first.
        let (order_by, direction) = match &query.sort {
            None => (OrderBy::Ended, SortDirection::Desc),
            Some(RunSort::StartedAt { direction }) => (OrderBy::Started, *direction),
            Some(RunSort::EndedAt { direction }) => (OrderBy::Ended, *direction),
            Some(RunSort::Metric { name, direction }) => (OrderBy::Metric(name), *direction),
        };
        let selection = Selection {
            experiment_uid: experiment.as_deref(),
            statuses: &query.statuses,
            parent,
            run_ids: &run_ids,
            started: Interval {
                from: query.started_from,
                before: query.started_before,
            },
            ended: Interval {
                from: query.ended_from,
                before: query.ended_before,
            },
            observed,
            labels: &query.labels,
            source: query
                .source
                .as_ref()
                .and_then(|source| Some((uid(&source.repository)?, source.commit.as_deref()))),
            parameters: &query.parameters,
            associations: query
                .cards
                .iter()
                .filter_map(|filter| {
                    Some(AssociationFilter {
                        card_uid: uid(&filter.card)?,
                        role: filter.role,
                        context: filter.context.as_deref(),
                    })
                })
                .collect(),
            metrics: query
                .metrics
                .iter()
                .map(|predicate| SeriesPredicate {
                    name: &predicate.name,
                    op: predicate.op,
                    value: predicate.value,
                })
                .collect(),
            complete_only: !query.include_pending,
            order_by,
            direction,
            after: after.map(|position| (position.value, position.after)),
            limit: size + 1,
        };

        let reader = HistoryReader::open(self.state, self.caller.data_tenant_id).await?;
        let mut selected = reader.select(&selection).await?;
        let more = selected.len() > size;
        selected.truncate(size);
        let next_cursor = match selected.last() {
            Some((after, value)) if more => Some(cursor(&SearchPosition {
                query: identity,
                experiment: experiment.clone(),
                value: *value,
                after: *after,
            })?),
            _ => None,
        };
        let ids: Vec<Uuid> = selected.iter().map(|(run, _)| *run).collect();
        let mut recorded: HashMap<Uuid, RecordedRun> = reader
            .recorded(&ids)
            .await?
            .into_iter()
            .map(|run| (run.run_id, run))
            .collect();
        let mut histories = reader.histories(&ids, observed).await?;
        // A hydrating query that ran without one of its sources proves no
        // selected recording complete.
        let degraded = reader.degraded();
        if degraded && selection.complete_only {
            return Err(BifrostError::QueryVisibilityUnavailable.into());
        }
        let mut items = Vec::with_capacity(ids.len());
        for id in &ids {
            // A selected Run always has a revision; one read again is never
            // older than the one that selected it.
            let Some(mut run) = recorded.remove(id) else {
                continue;
            };
            run.complete &= !degraded;
            let history = histories.remove(id).unwrap_or_default();
            items.push(Self::summarize(&run, &history)?);
        }
        let complete = items
            .iter()
            .all(|item| item.recording == Recording::Complete);
        Ok(Page {
            items,
            next_cursor,
            recording: recording(complete),
        })
    }

    /// One page of the Run `run_id`'s observations of metric `name` inside
    /// the query's observation bounds, in its order: accepted order
    /// ascending unless it names another.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for reversed bounds, a
    /// malformed page size, or a cursor of another read, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`,
    /// the permission denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.metrics", %run_id))]
    pub async fn metric_history(
        &self,
        run_id: &RunId,
        name: &str,
        query: &MetricHistoryQuery,
    ) -> Result<Page<MetricPoint>, WyrdError> {
        query.validate()?;
        let size = PageRequest {
            cursor: None,
            limit: query.limit,
        }
        .page_size()?;
        let identity = digest(&(
            run_id,
            name,
            MetricHistoryQuery {
                cursor: None,
                limit: None,
                ..query.clone()
            },
        ))?;
        let after = match &query.cursor {
            Some(cursor) => {
                let position: HistoryPosition = position(cursor)?;
                if position.query != identity {
                    return Err(WyrdError::experiment_invalid_input(
                        "cursor",
                        "belongs to another read",
                    ));
                }
                Some(position.after)
            }
            None => None,
        };
        let order = HistoryOrder {
            keys: query.order.unwrap_or_default(),
            direction: query.direction.unwrap_or(SortDirection::Asc),
        };
        let observed = Interval {
            from: query.observed_from,
            before: query.observed_before,
        };
        let (reader, run) = self.read(run_id, "experiment.run.metrics").await?;
        let mut points = reader
            .metric_history(
                run.run_id,
                name,
                (observed, order),
                after.as_ref().map(|keys| &keys[..]),
                size + 1,
            )
            .await?;
        let more = points.len() > size;
        points.truncate(size);
        let next_cursor = match points.last() {
            Some(last) if more => Some(cursor(&HistoryPosition {
                query: identity,
                after: order.key(last),
            })?),
            _ => None,
        };
        Ok(Page {
            items: points.iter().map(point).collect(),
            next_cursor,
            recording: recording(run.complete && !reader.degraded()),
        })
    }

    /// One page of the Run `run_id`'s named outputs under the path prefix
    /// `query` gives: the current selection of each path, and its earlier
    /// selections too when the query asks for history.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a malformed page size
    /// or cursor, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`, the permission
    /// denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.artifacts", %run_id))]
    pub async fn artifacts(
        &self,
        run_id: &RunId,
        query: &RunArtifactsQuery,
    ) -> Result<Page<RunArtifact>, WyrdError> {
        let size = PageRequest {
            cursor: None,
            limit: query.limit,
        }
        .page_size()?;
        let after: Option<(String, i64, i64)> =
            query.cursor.as_deref().map(position).transpose()?;
        let (reader, run) = self.read(run_id, "experiment.run.artifacts").await?;
        let associations = reader.associations(run.run_id).await?;
        // Associations are in recording order, so the last one of a path is
        // its current selection.
        let mut current: HashMap<&str, (i64, i64)> = HashMap::new();
        let outputs: Vec<_> = associations
            .iter()
            .filter(|association| association.row.role == CardRole::Output)
            .filter_map(|association| Some((association.row.path.as_deref()?, association)))
            .filter(|(path, _)| path.starts_with(&query.path))
            .collect();
        for (path, association) in &outputs {
            current.insert(path, (association.sequence, association.ordinal));
        }
        let mut listed: Vec<_> = outputs
            .iter()
            .map(|(path, association)| {
                let key = (
                    (*path).to_owned(),
                    association.sequence,
                    association.ordinal,
                );
                let selected =
                    current.get(path) == Some(&(association.sequence, association.ordinal));
                (key, selected, *association)
            })
            .filter(|(key, selected, _)| {
                (query.history || *selected) && after.as_ref().is_none_or(|after| key > after)
            })
            .collect();
        listed.sort_by(|(left, ..), (right, ..)| left.cmp(right));
        let more = listed.len() > size;
        listed.truncate(size);
        let next_cursor = match listed.last() {
            Some((key, ..)) if more => Some(cursor(key)?),
            _ => None,
        };
        let mut items = Vec::with_capacity(listed.len());
        for ((path, ..), selected, association) in listed {
            items.push(RunArtifact {
                path,
                card: association.row.card()?,
                recorded_at: association.recorded_at,
                current: selected,
            });
        }
        Ok(Page {
            items,
            next_cursor,
            recording: recording(run.complete && !reader.degraded()),
        })
    }

    /// One page of the completed files of the Run `run_id`'s current
    /// Artifact outputs, in Run-relative path order, filtered by `query`'s
    /// case-insensitive search, path prefix and content-type prefix before
    /// paging.
    ///
    /// The files come from the completed-object inventory, so a deleted
    /// Artifact lists nothing and a retried completion lists once.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a malformed page size
    /// or a cursor of another listing, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`,
    /// the permission denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.files", %run_id))]
    pub async fn files(
        &self,
        run_id: &RunId,
        query: &RunFilesQuery,
    ) -> Result<Page<RunFile>, WyrdError> {
        let size = PageRequest {
            cursor: None,
            limit: query.limit,
        }
        .page_size()?;
        let search = query.search.to_lowercase();
        let identity = digest(&(run_id.as_str(), &search, &query.prefix, &query.content_type))?;
        let after = query
            .cursor
            .as_deref()
            .map(position::<FilePosition>)
            .transpose()?;
        if after.as_ref().is_some_and(|after| after.query != identity) {
            return Err(WyrdError::experiment_invalid_input(
                "cursor",
                "belongs to another file listing",
            ));
        }
        let (reader, run) = self.read(run_id, "experiment.run.files").await?;
        // Associations are in recording order, so the last one of a path is
        // its current selection.
        let mut current: BTreeMap<&str, &AssociationRow> = BTreeMap::new();
        let associations = reader.associations(run.run_id).await?;
        for association in &associations {
            if let (CardRole::Output, Some(path)) = (association.row.role, &association.row.path) {
                current.insert(path, &association.row);
            }
        }
        current.retain(|_, row| row.card_kind == CardKind::Artifact.wire_name());
        let bound: Vec<(&str, &str)> = current
            .iter()
            .map(|(path, row)| (row.associated_card_uid.as_str(), *path))
            .collect();
        let mut files = reader
            .files(FilePage {
                bound: &bound,
                search: &search,
                prefix: &query.prefix,
                content_type: &query.content_type,
                after: after
                    .as_ref()
                    .map(|after| (after.path.as_str(), after.output_path.as_str())),
                limit: size + 1,
            })
            .await?;
        let more = files.len() > size;
        files.truncate(size);
        let next_cursor = match files.last() {
            Some(last) if more => Some(cursor(&FilePosition {
                query: identity,
                path: last.path.clone(),
                output_path: last.output_path.clone(),
            })?),
            _ => None,
        };
        let mut items = Vec::with_capacity(files.len());
        for file in files {
            let artifact = current
                .get(file.output_path.as_str())
                .ok_or_else(|| WyrdError::internal("a listed file has no bound output"))?
                .card()?;
            items.push(RunFile {
                path: file.path,
                output_path: file.output_path,
                artifact,
                relative_path: file.relative_path,
                size_bytes: file.size_bytes,
                content_type: file.content_type,
                sha256: file.sha256,
                recorded_at: file.recorded_at,
            });
        }
        Ok(Page {
            items,
            next_cursor,
            recording: recording(run.complete && !reader.degraded()),
        })
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::{SearchPosition, SortKey, cursor, position};

    /// A cursor names its query and its last Run, and anything else is
    /// refused as invalid input instead of restarting the listing.
    ///
    /// # Panics
    /// Panics when a cursor does not round-trip or a forged one is accepted.
    #[test]
    fn a_cursor_round_trips_and_a_forged_one_is_refused() {
        let after = Uuid::from_u128(7);
        let token = cursor(&SearchPosition {
            query: "digest".to_owned(),
            experiment: Some("experiment-uid".to_owned()),
            value: Some(SortKey::Micros(1_800_000_000_123_457)),
            after,
        })
        .expect("a position encodes");
        let read: SearchPosition = position(&token).expect("its own cursor decodes");
        assert_eq!(
            (
                read.query.as_str(),
                read.experiment.as_deref(),
                read.value,
                read.after
            ),
            (
                "digest",
                Some("experiment-uid"),
                Some(SortKey::Micros(1_800_000_000_123_457)),
                after
            )
        );

        let refused = position::<SearchPosition>("not-a-cursor").expect_err("a forged cursor");
        assert_eq!(refused.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
    }
}
