//! Experiment tracking behavior shared by HTTP and MCP.
//!
//! [`Tracking`] owns every Run operation for one caller. The Run's
//! registration row decides: a start, a recording batch, or an end is
//! accepted there first, under the row's lock, and only then staged to the
//! `bifrost.experiments` tables and awaited. A caller that gets no
//! acknowledgement retries with the same idempotency key, which restages
//! the same rows under the same batch identity, so Scribe keeps them once.
//! Reads take lifecycle and metadata from the registration and history from
//! Bifrost, and report a Run's recording complete only when the Run has
//! ended and every row its accepted operations recorded is visible.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Instant;

use arrow::array::RecordBatch;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::oneshot;
use uuid::Uuid;
use wyrd_runtime::Permission;
use wyrd_semver::VersionRange;
use wyrd_spec::envelope::CardKind;
use wyrd_spec::error::WyrdError;
use wyrd_spec::experiment::{
    CardAssociation, CardRole, DescriptionChange, EndRunRequest, ExperimentSelector,
    ExperimentSource, HardwareRecording, MetricHistoryQuery, MetricPoint, Page, PageRequest,
    RecordRunRequest, RecordRunResponse, Recording, RunArtifact, RunArtifactsQuery,
    RunCardAssociation, RunQuery, RunRecord, RunSort, RunStatus, RunSummary, SortDirection,
    StartRunRequest,
};
use wyrd_spec::ids::CardName;
use wyrd_spec::metadata::Labels;
use wyrd_spec::reference::CardRef;
use wyrd_spec::registry::DeclareCardRequest;
use wyrd_spec::vala::BifrostError;
use wyrd_spec::vala::ids::RunId;
use wyrd_sql::TenantConn;
use wyrd_sql::queries::cards::{get_card_by_ref, get_card_by_uid, get_latest_card_by_range};
use wyrd_sql::queries::experiment_runs::{
    ExperimentRunOperation, ExperimentRunRow, NewExperimentRun, accept_experiment_run_operation,
    experiment_run, experiment_runs, list_experiment_runs, register_experiment_run,
    started_experiment_run,
};
use wyrd_sql::row_types::cards::ParsedCardRow;

use super::history::{
    AssociationRow, HistoryReader, MetricRow, Operation, RecordedMetric, Revision, RunHistory,
};
use crate::audit;
use crate::components::auth::Caller;
use crate::components::cards::service as cards;
use crate::scribe_outbox::{ScribeTable, ScribeWrite};
use crate::state::{AppState, registry_db_error};

/// Most Runs one search reads before filtering.
// ponytail: a search hydrates and filters its candidate Runs in memory, so it
// sees only the newest SEARCH_SCAN Runs of its Experiment, status and parent
// filter; push metric and parameter predicates into the Bifrost query when an
// Experiment outgrows it.
const SEARCH_SCAN: i64 = 1_000;

/// A parameter a Run fixed, as its writer validates later values against.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FixedParameter {
    /// SHA-256 of the value's canonical JSON.
    digest: String,
    /// Sequence of the operation that fixed it.
    sequence: i64,
}

/// The current state of a Run its registration row holds: what a revision
/// is written from and what the single writer validates against. It is
/// never a copy of recorded history.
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
    /// Associated Model and Data Cards by UID, the contexts a metric may
    /// name.
    contexts: BTreeMap<String, CardRef>,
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
            sequence,
        }
    }

    /// The Run's current state as the revision of `sequence`.
    ///
    /// # Errors
    /// Returns an internal error when the row cannot be built.
    fn revision(&self, sequence: i64) -> Result<RecordBatch, WyrdError> {
        let source = self.state.source.as_ref();
        self.operation(sequence).revision(&Revision {
            run_name: self.state.run_name.as_deref(),
            parent_run_id: self.row.parent_run_id,
            status: &self.row.status,
            started_at: self.row.started_at,
            ended_at: self.row.ended_at,
            closed_sequence: self.row.closed_sequence,
            description: self.state.description.as_deref(),
            labels: &self.state.labels,
            source_repository_uid: source
                .and_then(|source| source.repository.as_ref())
                .and_then(|repository| repository.uid.as_ref())
                .map(wyrd_spec::ids::CardUid::as_str),
            source_commit: source.and_then(|source| source.commit.as_deref()),
            source_uri: source.and_then(|source| source.uri.as_deref()),
            source_dirty: source.and_then(|source| source.dirty),
            hardware_enabled: self.state.hardware.enabled,
            hardware_limitations: &self.state.hardware.limitations,
        })
    }

    /// Whether `history` shows every row the Run's accepted operations
    /// recorded, which only an ended Run can claim.
    fn recording(&self, history: &RunHistory) -> Recording {
        let count = |rows: usize| i64::try_from(rows).unwrap_or(i64::MAX);
        let complete = self.row.closed_sequence.is_some_and(|closed| {
            history.revision.is_some_and(|seen| seen >= closed)
                && history.metric_rows == self.row.metric_rows
                && history.parameters.len() == self.state.parameters.len()
                && count(history.associations.len()) == self.row.association_rows
        });
        if complete {
            Recording::Complete
        } else {
            Recording::Pending
        }
    }

    /// `metric` as a public point, its contexts named by the Run's
    /// associated Cards.
    fn point(&self, metric: &RecordedMetric) -> MetricPoint {
        let context = |uid: &Option<String>| {
            uid.as_ref()
                .and_then(|uid| self.state.contexts.get(uid))
                .cloned()
        };
        MetricPoint {
            name: metric.name.clone(),
            value: metric.value,
            step: metric.step,
            timestamp: metric.observed_at,
            recorded_at: metric.recorded_at,
            model: context(&metric.model_uid),
            data: context(&metric.data_uid),
        }
    }

    /// The Run and what `history` shows of it, as its public summary.
    fn summary(&self, history: &RunHistory) -> RunSummary {
        RunSummary {
            run_id: self.run_id(),
            experiment_ref: self.state.experiment.clone(),
            run_name: self.state.run_name.clone(),
            parent_run_id: self
                .row
                .parent_run_id
                .map(|parent| RunId::from_string(parent.to_string())),
            status: self.status,
            started_at: self.row.started_at,
            ended_at: self.row.ended_at,
            description: self.state.description.clone(),
            labels: self.state.labels.clone(),
            parameters: history.parameters.clone(),
            metrics: history
                .latest
                .iter()
                .map(|metric| self.point(metric))
                .collect(),
            source: self.state.source.clone(),
            recording: self.recording(history),
        }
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

/// Where a search page ended: the query it belongs to and its last Run.
#[derive(Debug, Serialize, Deserialize)]
struct SearchPosition {
    /// Content hash of the query without its paging.
    query: String,
    /// Last Run of the previous page.
    after: Uuid,
}

/// What a search orders one Run by.
#[derive(Debug, Clone, Copy)]
struct SortKey {
    /// The Run, which breaks every tie.
    run_id: Uuid,
    /// When the Run started.
    started_at: DateTime<Utc>,
    /// When the Run ended; absent while it runs.
    ended_at: Option<DateTime<Utc>>,
    /// Latest value of the metric series the sort names; absent when the
    /// Run never recorded it or the sort names no metric.
    metric: Option<f64>,
}

impl SortKey {
    /// Order this Run against `other` under `sort`.
    ///
    /// A Run missing the sorted value comes after every Run that has it,
    /// whatever the direction, so "best" never selects a Run without the
    /// metric. Ties fall to the Run id and metric values compare by
    /// [`f64::total_cmp`], so the order is total and a page boundary is
    /// stable.
    fn order(&self, other: &Self, sort: &RunSort) -> Ordering {
        fn directed<T>(
            direction: SortDirection,
            left: Option<T>,
            right: Option<T>,
            compare: impl Fn(&T, &T) -> Ordering,
        ) -> Ordering {
            match (left, right) {
                (Some(left), Some(right)) => match direction {
                    SortDirection::Asc => compare(&left, &right),
                    SortDirection::Desc => compare(&right, &left),
                },
                (left, right) => right.is_some().cmp(&left.is_some()),
            }
        }
        match sort {
            RunSort::StartedAt { direction } => directed(
                *direction,
                Some(self.started_at),
                Some(other.started_at),
                Ord::cmp,
            ),
            RunSort::EndedAt { direction } => {
                directed(*direction, self.ended_at, other.ended_at, Ord::cmp)
            }
            RunSort::Metric { direction, .. } => {
                directed(*direction, self.metric, other.metric, f64::total_cmp)
            }
        }
        .then_with(|| self.run_id.cmp(&other.run_id))
    }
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

    /// Each registered Run among `runs` with what is visible of its history.
    ///
    /// The history is read first and the registration after it. An operation
    /// commits its registration before it stages its rows, so a registration
    /// read after the history is never older than the rows it describes:
    /// every visible metric names a context the registration holds.
    ///
    /// # Errors
    /// Returns the errors of [`HistoryReader::open`] and
    /// [`HistoryReader::histories`], and registry errors.
    async fn current(&self, runs: &[Uuid]) -> Result<Vec<(Run, RunHistory)>, WyrdError> {
        let reader = HistoryReader::open(self.state, self.caller.data_tenant_id).await?;
        let mut histories = reader.histories(runs).await?;
        let mut conn = self.conn().await?;
        let rows = experiment_runs(&mut conn, runs)
            .await
            .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;
        rows.into_iter()
            .map(|row| {
                let run = Run::decode(row)?;
                let history = histories.remove(&run.row.run_id).unwrap_or_default();
                Ok((run, history))
            })
            .collect()
    }

    /// The registered Run `run` with what is visible of its history, read
    /// as [`Self::current`] reads them.
    ///
    /// # Errors
    /// Returns the errors of [`Self::current`].
    async fn one(&self, run: &Run) -> Result<(Run, RunHistory), WyrdError> {
        self.current(&[run.row.run_id])
            .await?
            .pop()
            .ok_or_else(|| WyrdError::internal("a registered Run is never removed"))
    }

    /// The public summary of `run` as it currently reads.
    ///
    /// # Errors
    /// Returns the errors of [`Self::current`].
    async fn summary(&self, run: &Run) -> Result<RunSummary, WyrdError> {
        let (run, history) = self.one(run).await?;
        Ok(run.summary(&history))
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
                let revision = run.revision(0)?;
                self.stage(&run, 0, vec![(ScribeTable::ExperimentRuns, revision)])
                    .await?;
            }
            return self.summary(&run).await;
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
            contexts: BTreeMap::new(),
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
        let revision = run.revision(0)?;
        self.stage(&run, 0, vec![(ScribeTable::ExperimentRuns, revision)])
            .await?;
        Ok(run.summary(&RunHistory::default()))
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
        self.summary(&run).await
    }

    /// Record one batch on the running Run `run_id`.
    ///
    /// The batch is accepted as a whole or not at all. Repeating it with
    /// the same key and content records nothing twice.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid batch, a
    /// Card of the wrong kind, or a metric context the Run has not
    /// associated; `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`;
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
        let run = if replay {
            run
        } else {
            let state = Self::recorded(&run, request, &associations)?;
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
        let context = |card: Option<&CardRef>| {
            card.and_then(|card| Self::context(&run.state, card))
                .map(ToOwned::to_owned)
        };
        let metrics = request
            .metrics
            .iter()
            .map(|metric| {
                Ok(MetricRow {
                    metric,
                    observed_at: metric.timestamp().ok_or_else(|| {
                        WyrdError::experiment_invalid_input("metrics", "a metric has no timestamp")
                    })?,
                    model_uid: context(metric.model()),
                    data_uid: context(metric.data()),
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
        ];
        if !request.labels.is_empty()
            || !request.description.is_keep()
            || request.hardware.is_some()
        {
            writes.push((ScribeTable::ExperimentRuns, run.revision(sequence)?));
        }
        self.stage(&run, sequence, writes).await?;
        Ok(RecordRunResponse {
            run_id: run.run_id(),
        })
    }

    /// The UID of the Model or Data Card `card` among `state`'s associated
    /// contexts.
    fn context<'s>(state: &'s RunState, card: &CardRef) -> Option<&'s str> {
        state
            .contexts
            .iter()
            .find(|(_, context)| {
                context.kind == card.kind
                    && context.name == card.name
                    && context.version == card.version
            })
            .map(|(uid, _)| uid.as_str())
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
                card_uid: card.card_uid.to_string(),
                card_kind: card.kind.wire_name().to_owned(),
                role: association.role,
                context: association.context.clone(),
                path: association.path.clone(),
            });
        }
        Ok(rows)
    }

    /// `run`'s state after it accepts `request`, whose associations resolve
    /// to `associations`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` for another value of
    /// a fixed parameter and `WYRD_EXPERIMENT_422_INVALID_INPUT` for a
    /// metric context the Run has not associated.
    fn recorded(
        run: &Run,
        request: &RecordRunRequest,
        associations: &[AssociationRow],
    ) -> Result<RunState, WyrdError> {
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
        for (association, row) in request.associations.iter().zip(associations) {
            if matches!(association.card.kind, CardKind::Model | CardKind::Data) {
                let mut card = association.card.clone();
                card.uid = row.card_uid.parse().ok();
                state.contexts.insert(row.card_uid.clone(), card);
            }
        }
        for metric in &request.metrics {
            for (field, card) in [
                ("metrics.model", metric.model()),
                ("metrics.data", metric.data()),
            ] {
                if card.is_some_and(|card| Self::context(&state, card).is_none()) {
                    return Err(WyrdError::experiment_invalid_input(
                        field,
                        "the Card is not associated with this Run; associate it first",
                    ));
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
        let revision = run.revision(sequence)?;
        self.stage(
            &run,
            sequence,
            vec![(ScribeTable::ExperimentRuns, revision)],
        )
        .await?;
        self.summary(&run).await
    }

    /// Read the Run `run_id` with its associated Cards and hardware state.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`, the permission denial,
    /// and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.read", %run_id))]
    pub async fn get(&self, run_id: &RunId) -> Result<RunRecord, WyrdError> {
        let (run, history) = self.read(run_id, "experiment.run.read").await?;
        let mut conn = self.conn().await?;
        let mut cards = Vec::with_capacity(history.associations.len());
        for association in &history.associations {
            cards.push(RunCardAssociation {
                card: Self::recorded_card(&mut conn, &association.row.card_uid).await?,
                role: association.row.role,
                context: association.row.context.clone(),
            });
        }
        conn.commit().await.map_err(registry_db_error)?;
        Ok(RunRecord {
            summary: run.summary(&history),
            cards,
            hardware: run.state.hardware,
        })
    }

    /// The Run `run_id` and its visible history, after the caller's read is
    /// authorized and audited as `operation`.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`, the permission denial,
    /// and read errors.
    async fn read(&self, run_id: &RunId, operation: &str) -> Result<(Run, RunHistory), WyrdError> {
        self.authorize(
            &Permission::card_read(),
            operation,
            &format!("run:{run_id}"),
        )?;
        let mut conn = self.conn().await?;
        let run = Self::load(&mut conn, run_id, false).await?;
        conn.commit().await.map_err(registry_db_error)?;
        self.one(&run).await
    }

    /// The exact reference of the recorded Card `uid`.
    ///
    /// # Errors
    /// Returns an internal error for a malformed UID and registry errors.
    async fn recorded_card(conn: &mut TenantConn<'_>, uid: &str) -> Result<CardRef, WyrdError> {
        let uid = uid
            .parse()
            .map_err(|_| WyrdError::internal("a recorded Card UID is malformed"))?;
        Ok(card_ref(&get_card_by_uid(conn, &uid).await?))
    }

    /// The UID of the Card at the exact reference `card`, `None` when the
    /// tenant has no such Card, so a filter naming it matches nothing.
    ///
    /// # Errors
    /// Returns registry errors other than not-found.
    async fn uid(conn: &mut TenantConn<'_>, card: &CardRef) -> Result<Option<String>, WyrdError> {
        match get_card_by_ref(conn, card.kind.clone(), &card.name, &card.version).await {
            Ok(row) => Ok(Some(row.card_uid.to_string())),
            Err(WyrdError::RegistryCardNotFound { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Search the tenant's Runs: every filter of `query` must hold, the
    /// order is the query's explicit sort or latest finished first, and pages are
    /// continued by the cursor the previous page returned.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid query or a
    /// cursor of another query, the permission denial, and read errors.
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
                Some(position.after)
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
        let experiments = match &query.experiment {
            None => None,
            Some(ExperimentSelector::Exact(card)) => match Self::uid(&mut conn, card).await? {
                Some(uid) => Some(vec![uid]),
                None => return Ok(empty),
            },
            Some(ExperimentSelector::Name(name)) => {
                let range = VersionRange::default();
                match get_latest_card_by_range(&mut conn, CardKind::Experiment, name, &range).await
                {
                    Ok(row) => Some(vec![row.card_uid.to_string()]),
                    Err(WyrdError::RegistryCardNotFound { .. }) => return Ok(empty),
                    Err(error) => return Err(error),
                }
            }
        };
        let mut named: HashMap<String, String> = HashMap::new();
        let sort_cards = match &query.sort {
            Some(RunSort::Metric { model, data, .. }) => [model.as_ref(), data.as_ref()],
            _ => [None, None],
        };
        let mut cards: Vec<&CardRef> = query.cards.iter().map(|filter| &filter.card).collect();
        for metric in &query.metrics {
            cards.extend(metric.model.iter().chain(&metric.data));
        }
        cards.extend(query.source.iter().map(|source| &source.repository));
        cards.extend(sort_cards.into_iter().flatten());
        for card in cards {
            match Self::uid(&mut conn, card).await? {
                Some(uid) => named.insert(card.to_string(), uid),
                None => return Ok(empty),
            };
        }
        let statuses: Vec<String> = query
            .statuses
            .iter()
            .map(|status| status.as_str().to_owned())
            .collect();
        let parent = query.parent_run_id.as_ref().map(run_uuid).transpose();
        let Ok(parent) = parent else {
            return Ok(empty);
        };
        let rows = list_experiment_runs(
            &mut conn,
            experiments.as_deref(),
            (!statuses.is_empty()).then_some(statuses.as_slice()),
            parent,
            SEARCH_SCAN,
        )
        .await
        .map_err(registry_db_error)?;
        conn.commit().await.map_err(registry_db_error)?;

        let uid = |card: &CardRef| named.get(&card.to_string()).map(String::as_str);
        let optional = |card: &Option<CardRef>| card.as_ref().map(uid);
        let selected = |run: &Run| {
            let labelled = query
                .labels
                .iter()
                .all(|(key, value)| run.state.labels.get(key) == Some(value));
            let sourced = query.source.as_ref().is_none_or(|filter| {
                run.state.source.as_ref().is_some_and(|source| {
                    let repository = source
                        .repository
                        .as_ref()
                        .and_then(|repository| repository.uid.as_ref())
                        .map(wyrd_spec::ids::CardUid::as_str);
                    repository == uid(&filter.repository)
                        && filter
                            .commit
                            .as_ref()
                            .is_none_or(|commit| source.commit.as_ref() == Some(commit))
                })
            });
            labelled && sourced
        };
        let mut ids = Vec::new();
        for row in rows {
            let run = Run::decode(row)?;
            if selected(&run) {
                ids.push(run.row.run_id);
            }
        }
        let current = self.current(&ids).await?;

        // The latest value of the series a predicate or sort names.
        let latest = |history: &RunHistory, name: &str, context: [Option<Option<&str>>; 2]| {
            let [model, data] = context;
            history
                .latest
                .iter()
                .find(|metric| {
                    metric.name == name
                        && model.is_none_or(|uid| metric.model_uid.as_deref() == uid)
                        && data.is_none_or(|uid| metric.data_uid.as_deref() == uid)
                })
                .map(|metric| metric.value)
        };
        let mut matches: Vec<(Run, RunHistory)> = Vec::new();
        for (run, history) in current {
            if !selected(&run) {
                continue;
            }
            let parameters = query
                .parameters
                .iter()
                .all(|(name, value)| history.parameters.get(name) == Some(value));
            let metrics = query.metrics.iter().all(|predicate| {
                let context = [optional(&predicate.model), optional(&predicate.data)];
                latest(&history, &predicate.name, context)
                    .is_some_and(|value| predicate.op.holds(value, predicate.value))
            });
            let associated = query.cards.iter().all(|filter| {
                history.associations.iter().any(|association| {
                    Some(association.row.card_uid.as_str()) == uid(&filter.card)
                        && filter.role.is_none_or(|role| role == association.row.role)
                        && filter
                            .context
                            .as_ref()
                            .is_none_or(|context| association.row.context.as_ref() == Some(context))
                })
            });
            let visible = query.include_pending || run.recording(&history) == Recording::Complete;
            if parameters && metrics && associated && visible {
                matches.push((run, history));
            }
        }

        // Unless the query orders otherwise, the latest finished Run is first.
        let sort = query.sort.clone().unwrap_or(RunSort::EndedAt {
            direction: SortDirection::Desc,
        });
        let key = |run: &Run, history: &RunHistory| SortKey {
            run_id: run.row.run_id,
            started_at: run.row.started_at,
            ended_at: run.row.ended_at,
            metric: match &sort {
                RunSort::Metric {
                    name, model, data, ..
                } => latest(history, name, [optional(model), optional(data)]),
                _ => None,
            },
        };
        matches.sort_by(|(left, left_history), (right, right_history)| {
            key(left, left_history).order(&key(right, right_history), &sort)
        });

        let start = match after {
            Some(after) => matches
                .iter()
                .position(|(run, _)| run.row.run_id == after)
                .map(|index| index + 1)
                .ok_or_else(|| {
                    WyrdError::experiment_invalid_input(
                        "cursor",
                        "its Run no longer matches the query; start the search again",
                    )
                })?,
            None => 0,
        };
        let more = matches.len() > start + size;
        let page: Vec<&(Run, RunHistory)> = matches.iter().skip(start).take(size).collect();
        let next_cursor = match page.last() {
            Some((last, _)) if more => Some(cursor(&SearchPosition {
                query: identity,
                after: last.row.run_id,
            })?),
            _ => None,
        };
        let items: Vec<RunSummary> = page
            .iter()
            .map(|(run, history)| run.summary(history))
            .collect();
        let recording = if items
            .iter()
            .all(|item| item.recording == Recording::Complete)
        {
            Recording::Complete
        } else {
            Recording::Pending
        };
        Ok(Page {
            items,
            next_cursor,
            recording,
        })
    }

    /// One page of the Run `run_id`'s observations of metric `name`, in
    /// recording order, narrowed to the exact contexts `query` names.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a malformed context
    /// reference, page size, or cursor, `WYRD_EXPERIMENT_404_RUN_NOT_FOUND`,
    /// the permission denial, and read errors.
    #[tracing::instrument(skip_all, fields(operation = "experiment.run.metrics", %run_id))]
    pub async fn metric_history(
        &self,
        run_id: &RunId,
        name: &str,
        query: &MetricHistoryQuery,
    ) -> Result<Page<MetricPoint>, WyrdError> {
        let size = PageRequest {
            cursor: None,
            limit: query.limit,
        }
        .page_size()?;
        let after: Option<(i64, i64)> = query.cursor.as_deref().map(position).transpose()?;
        let (run, history) = self.read(run_id, "experiment.run.metrics").await?;
        let mut contexts = [None, None];
        for (slot, (field, card)) in contexts
            .iter_mut()
            .zip([("model", &query.model), ("data", &query.data)])
        {
            let Some(card) = card else { continue };
            let card: CardRef = card.parse().map_err(|_| {
                WyrdError::experiment_invalid_input(field, "is not an exact Card reference")
            })?;
            match Self::context(&run.state, &card) {
                Some(uid) => *slot = Some(uid),
                // A context the Run never associated has no observations.
                None => {
                    return Ok(Page {
                        items: Vec::new(),
                        next_cursor: None,
                        recording: run.recording(&history),
                    });
                }
            }
        }
        let reader = HistoryReader::open(self.state, self.caller.data_tenant_id).await?;
        let mut points = reader
            .metric_history(
                run.row.run_id,
                name,
                (contexts[0], contexts[1]),
                after,
                size + 1,
            )
            .await?;
        // Name the points' contexts from a registration no older than them.
        let (run, history) = self.one(&run).await?;
        let more = points.len() > size;
        points.truncate(size);
        let next_cursor = match points.last() {
            Some(last) if more => Some(cursor(&(last.sequence, last.ordinal))?),
            _ => None,
        };
        Ok(Page {
            items: points.iter().map(|point| run.point(point)).collect(),
            next_cursor,
            recording: run.recording(&history),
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
        let (run, history) = self.read(run_id, "experiment.run.artifacts").await?;
        // Associations are in recording order, so the last one of a path is
        // its current selection.
        let mut current: HashMap<&str, (i64, i64)> = HashMap::new();
        let outputs: Vec<_> = history
            .associations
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
        let mut conn = self.conn().await?;
        let mut items = Vec::with_capacity(listed.len());
        for ((path, ..), selected, association) in listed {
            items.push(RunArtifact {
                path,
                card: Self::recorded_card(&mut conn, &association.row.card_uid).await?,
                recorded_at: association.recorded_at,
                current: selected,
            });
        }
        conn.commit().await.map_err(registry_db_error)?;
        Ok(Page {
            items,
            next_cursor,
            recording: run.recording(&history),
        })
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, TimeZone as _, Utc};
    use uuid::Uuid;
    use wyrd_spec::experiment::{RunSort, SortDirection};

    use super::{SearchPosition, SortKey, cursor, position};

    /// A Run numbered `run` that started at second `run`, ended at second
    /// `ended` and last recorded `metric`.
    fn key(run: u8, ended: Option<i64>, metric: Option<f64>) -> SortKey {
        let at = |second: i64| -> DateTime<Utc> {
            Utc.timestamp_opt(second, 0)
                .single()
                .expect("a valid instant")
        };
        SortKey {
            run_id: Uuid::from_u128(u128::from(run)),
            started_at: at(i64::from(run)),
            ended_at: ended.map(at),
            metric,
        }
    }

    /// The Run numbers of `keys` in the order `sort` gives them.
    fn sorted(mut keys: Vec<SortKey>, sort: &RunSort) -> Vec<u128> {
        keys.sort_by(|left, right| left.order(right, sort));
        keys.iter().map(|key| key.run_id.as_u128()).collect()
    }

    /// The metric sort a "best Run" search uses.
    fn by_metric(direction: SortDirection) -> RunSort {
        RunSort::Metric {
            name: "auc".to_owned(),
            model: None,
            data: None,
            direction,
        }
    }

    /// Latest finished first puts the newest ended Run first and every
    /// unfinished Run after the finished ones, in either direction.
    ///
    /// # Panics
    /// Panics when an unfinished Run sorts before a finished one.
    #[test]
    fn unfinished_runs_sort_after_finished_ones() {
        let runs = vec![
            key(1, Some(10), None),
            key(2, None, None),
            key(3, Some(20), None),
        ];
        let latest = RunSort::EndedAt {
            direction: SortDirection::Desc,
        };
        let oldest = RunSort::EndedAt {
            direction: SortDirection::Asc,
        };
        assert_eq!(sorted(runs.clone(), &latest), [3, 1, 2]);
        assert_eq!(sorted(runs, &oldest), [1, 3, 2]);
    }

    /// Best is the direction the caller names: a Run that never recorded
    /// the metric is last both ways, and equal values fall to the Run id so
    /// a page boundary is stable.
    ///
    /// # Panics
    /// Panics when a missing value sorts first or a tie is not broken by id.
    #[test]
    fn best_follows_the_direction_and_missing_metrics_are_last() {
        let runs = vec![
            key(1, None, Some(0.7)),
            key(2, None, None),
            key(3, None, Some(0.9)),
            key(4, None, Some(0.7)),
        ];
        assert_eq!(
            sorted(runs.clone(), &by_metric(SortDirection::Desc))[..2],
            [3, 1]
        );
        assert_eq!(
            sorted(runs.clone(), &by_metric(SortDirection::Asc))[..2],
            [1, 4]
        );
        for direction in [SortDirection::Asc, SortDirection::Desc] {
            assert_eq!(sorted(runs.clone(), &by_metric(direction)).last(), Some(&2));
        }
    }

    /// A value that is not a number orders as the largest value: last
    /// ascending and first descending. Recording refuses such a value; the
    /// one fixed position keeps the order transitive if one is ever read.
    ///
    /// # Panics
    /// Panics when the value is ordered between two numbers.
    #[test]
    fn a_value_that_is_not_a_number_has_one_position() {
        let runs = vec![
            key(1, None, Some(0.9)),
            key(2, None, Some(f64::NAN)),
            key(3, None, Some(0.7)),
        ];
        assert_eq!(
            sorted(runs.clone(), &by_metric(SortDirection::Asc)),
            [3, 1, 2]
        );
        assert_eq!(sorted(runs, &by_metric(SortDirection::Desc)), [2, 1, 3]);
    }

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
            after,
        })
        .expect("a position encodes");
        let read: SearchPosition = position(&token).expect("its own cursor decodes");
        assert_eq!((read.query.as_str(), read.after), ("digest", after));

        let refused = position::<SearchPosition>("not-a-cursor").expect_err("a forged cursor");
        assert_eq!(refused.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
    }
}
