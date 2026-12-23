//! Experiment tracking: start or resume a Run, record into it, and read Runs.
//!
//! [`Experiments`] is the tenant-scoped handle. Starting or resuming returns an
//! [`ExperimentRun`] whose logging calls validate and enqueue synchronously;
//! a background task delivers the queue to the server in periodic batches,
//! and [`ExperimentRun::end`] is the one awaited completion. A successful
//! logging call means the bounded local queue accepted the record, not that
//! the server holds it: delivery failures surface on a later logging call and
//! on `end`, and a full queue refuses the record instead of dropping it.

use std::collections::{BTreeMap, HashMap};
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::cards::CardSelector;
use arrow::array::{Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::ipc::reader::StreamReader;
use arrow::record_batch::RecordBatch;
use chrono::Utc;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
pub use wyrd_spec::card::common::ParameterValue;
use wyrd_spec::error::WyrdError;
pub use wyrd_spec::experiment::{
    CardFilter, Comparison, ExperimentSelector, ExperimentSource, HardwareLimitation,
    HardwareMeasurement, HardwareRecording, Metric, MetricHistoryOrder, MetricHistoryQuery,
    MetricPoint, MetricPredicate, Page, Parameter, RecordArtifact, RunArtifact, RunArtifactKind,
    RunArtifactsQuery, RunCardAssociation, RunFile, RunFilesQuery, RunQuery, RunRecord, RunSort,
    RunStatus, RunSummary, SortDirection, SourceFilter,
};
use wyrd_spec::experiment::{
    DescriptionChange, MAX_BATCH_ITEMS, MAX_BATCH_METRICS, TABLE_OUTPUT_IDENTITY_COLUMNS,
    validate_table_output_name,
};
pub use wyrd_spec::experiment::{
    EndRunRequest, RecordRunRequest, RecordRunResponse, StartRunRequest,
};
use wyrd_spec::ids::{CardName, CardUid};
use wyrd_spec::metadata::{LabelKey, LabelValue, Labels};
use wyrd_spec::reference::CardRef;
use wyrd_spec::vala::api::PhysicalLayoutWire;
pub use wyrd_spec::vala::ids::RunId;

mod hardware;
mod publish;
mod table;

pub use publish::{ArtifactSource, LoggedCard};
pub use table::TableData;

pub use crate::storage::DownloadOutcome;

use crate::bifrost::{Bifrost, BifrostOptions, TableConfig};
use crate::client::WyrdClient;

/// Resolved Bifrost table reference returned by [`ExperimentRun::log_table`],
/// [`ExperimentRun::log_table_ipc`], and [`ExperimentRun::log_table_batches`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTableOutput {
    /// Logical output name within the Run.
    pub name: String,
    /// Resolved Bifrost table identity.
    pub table_uid: String,
    /// Resolved Bifrost table name (`<namespace>.<name>`).
    pub table_name: String,
}

/// Collection path of the tracking Run resource.
const RUNS: &str = "/v1/experiments/runs";
/// How often a Run's queued records are delivered.
const DELIVERY_INTERVAL: Duration = Duration::from_secs(1);
/// Most records a Run holds locally before logging is refused.
const QUEUE_CAPACITY: usize = 10_000;
/// Columns every native table output is Bloom-filtered on, whatever layout
/// it declares.
const IDENTITY_BLOOMS: [&str; 4] = [
    "experiment_card_uid",
    "experiment_name",
    "experiment_version",
    "run_id",
];
/// Attempts the final drain gives one batch the server keeps deferring.
const FINAL_ATTEMPTS: u32 = 5;

/// Cheap-to-clone, tenant-scoped Experiment tracking handle.
///
/// Shaped like [`Cards`](crate::cards::Cards): one `Arc`-shared authenticated
/// client and no state of its own. Reads never start a writer.
#[derive(Clone)]
pub struct Experiments {
    /// Shared authenticated client owning transport and credentials.
    client: Arc<WyrdClient>,
}

impl Debug for Experiments {
    /// Prints the handle without its client, which holds credential material.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("Experiments").finish_non_exhaustive()
    }
}

impl WyrdClient {
    /// Experiment tracking as this client's principal. Nothing is sent: the
    /// first tracking request completes any credential exchange the client
    /// still requires.
    #[must_use]
    pub fn experiments(&self) -> Experiments {
        Experiments {
            client: Arc::new(self.clone()),
        }
    }
}

impl Experiments {
    /// Connect the handle through the ambient client, as
    /// [`WyrdClient::from_global`] resolves it.
    ///
    /// # Errors
    /// Returns a Wyrd error when the global config cannot be read, no
    /// credential resolves, or a required exchange is refused or unreachable.
    pub async fn connect() -> Result<Self, WyrdError> {
        Ok(Self {
            client: Arc::new(WyrdClient::connect_ambient().await?),
        })
    }

    /// Connect the handle as `client`'s principal, used as given.
    ///
    /// # Errors
    /// Returns the server's stable error when the client's required exchange
    /// is refused or unreachable.
    pub async fn connect_with(client: &WyrdClient) -> Result<Self, WyrdError> {
        Ok(Self {
            client: Arc::new(client.connected().await?),
        })
    }

    /// Start one fresh Run and return its recording handle.
    ///
    /// A name selects the latest Active Experiment, declaring a minimal one
    /// when none exists; an exact reference is used as given. Must be called
    /// inside a Tokio runtime, which runs the Run's periodic delivery.
    ///
    /// # Errors
    /// Returns the server's stable error when the caller may not write the
    /// Experiment, the Experiment or parent Run does not exist, or the parent
    /// is closed.
    pub async fn start_run(&self, start: StartRun) -> Result<ExperimentRun, WyrdError> {
        let summary = self.start(&start.request).await?;
        let hardware = start.record_hardware.then(HardwareRecording::default);
        Ok(self.recording(&summary, ResumeState::default(), hardware))
    }

    /// Send one start request and return the started Run, without opening a
    /// recording handle: for a tool that holds the typed request document.
    /// Repeating the request returns the Run it started.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid request,
    /// and the server's stable error as [`Self::start_run`] does.
    pub async fn start(&self, request: &StartRunRequest) -> Result<RunSummary, WyrdError> {
        request.validate()?;
        self.post(RUNS, request).await
    }

    /// Check that one unfinished Run can be continued and return it, without
    /// opening a recording handle.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown or
    /// unreadable Run and `WYRD_EXPERIMENT_409_RUN_CLOSED` for a terminal one.
    pub async fn resume(&self, run_id: &RunId) -> Result<RunSummary, WyrdError> {
        self.client
            .http
            .request_json(Method::POST, &run_path(run_id, "/resume"), None::<&()>)
            .await
    }

    /// Send one recording batch for a running Run and wait for the server to
    /// accept it. Repeating the batch records nothing twice.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid batch,
    /// `WYRD_EXPERIMENT_409_RUN_CLOSED` for a terminal Run,
    /// `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` for another value of a fixed
    /// parameter, and `WYRD_EXPERIMENT_409_REQUEST_CONFLICT` when the retry
    /// identity was used with other content.
    pub async fn record(
        &self,
        run_id: &RunId,
        request: &RecordRunRequest,
    ) -> Result<RecordRunResponse, WyrdError> {
        request.validate()?;
        self.post(&run_path(run_id, "/records"), request).await
    }

    /// Send one end request for a Run and return the ended Run. Ending again
    /// with the status a Run already has succeeds.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a status that is not
    /// terminal and `WYRD_EXPERIMENT_409_STATUS_CONFLICT` when the Run ended
    /// with another status.
    pub async fn end(
        &self,
        run_id: &RunId,
        request: &EndRunRequest,
    ) -> Result<RunSummary, WyrdError> {
        request.validate()?;
        self.post(&run_path(run_id, "/end"), request).await
    }

    /// End a Run with `status` under a fresh retry identity and return the
    /// ended Run, without a recording handle: how a projection repeats the
    /// end of a handle that already ended its Run.
    ///
    /// # Errors
    /// As [`Self::end`].
    pub async fn end_run(
        &self,
        run_id: &RunId,
        status: RunStatus,
    ) -> Result<RunSummary, WyrdError> {
        self.end(
            run_id,
            &EndRunRequest {
                idempotency_key: Uuid::now_v7(),
                status,
            },
        )
        .await
    }

    /// Resume one unfinished Run and return a new recording handle for it.
    ///
    /// `options` configure only this handle: with hardware recording, the
    /// handle samples its own producer and keeps every limitation the Run
    /// already recorded; without it, nothing the Run recorded about hardware
    /// changes. Records an earlier handle accepted locally but never delivered
    /// are not recovered.
    ///
    /// Before returning, the handle seeds its local parameter cache, uploaded
    /// file reference cache, and bound native table outputs from existing Run
    /// reads (`get_run`, `list_artifacts`, and `list_files`). Read failures are
    /// returned explicitly; the accepted read-visibility gap remains.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown or
    /// unreadable Run, `WYRD_EXPERIMENT_409_RUN_CLOSED` for a terminal one,
    /// and any error returned by the Run readback queries.
    pub async fn resume_run(
        &self,
        run_id: &RunId,
        options: ResumeRun,
    ) -> Result<ExperimentRun, WyrdError> {
        let resumed = self.resume(run_id).await?;
        let record = self.get_run(run_id).await?;
        let hardware = options.record_hardware.then_some(record.hardware);

        let mut parameters = HashMap::new();
        for (name, value) in &resumed.parameters {
            parameters.insert(name.clone(), value.clone());
        }
        for (name, value) in record.summary.parameters {
            parameters.insert(name, value);
        }

        let (file_storage_paths, bound_tables) = self.current_artifact_state(run_id).await?;
        let uploaded = if file_storage_paths.is_empty() {
            HashMap::new()
        } else {
            self.restore_uploaded_files(run_id, &file_storage_paths)
                .await?
        };

        Ok(self.recording(
            &resumed,
            ResumeState {
                parameters,
                uploaded,
                bound_tables,
            },
            hardware,
        ))
    }

    /// Read all current `list_artifacts` entries for `run_id`, splitting file
    /// storage paths and bound native table outputs.
    async fn current_artifact_state(
        &self,
        run_id: &RunId,
    ) -> Result<(HashMap<String, String>, BTreeMap<String, RunTableOutput>), WyrdError> {
        let mut file_storage_paths = HashMap::new();
        let mut bound_tables = BTreeMap::new();
        let mut query = RunArtifactsQuery {
            path: String::new(),
            history: false,
            cursor: None,
            limit: Some(200),
        };
        loop {
            let page = self.list_artifacts(run_id, &query).await?;
            for item in page.items {
                match item {
                    RunArtifact::File {
                        path,
                        storage_path,
                        current: true,
                        ..
                    } => {
                        file_storage_paths.insert(path, storage_path);
                    }
                    RunArtifact::Table {
                        path,
                        table_uid,
                        table_name,
                        current: true,
                        ..
                    } => {
                        bound_tables.insert(
                            path.clone(),
                            RunTableOutput {
                                name: path,
                                table_uid,
                                table_name,
                            },
                        );
                    }
                    RunArtifact::File { current: false, .. }
                    | RunArtifact::Table { current: false, .. } => {}
                }
            }
            match page.next_cursor {
                Some(cursor) => query.cursor = Some(cursor),
                None => break,
            }
        }
        Ok((file_storage_paths, bound_tables))
    }

    /// Read current stored files for `run_id` and match them with
    /// `file_storage_paths` to seed the handle's upload cache on resume.
    async fn restore_uploaded_files(
        &self,
        run_id: &RunId,
        file_storage_paths: &HashMap<String, String>,
    ) -> Result<HashMap<String, UploadedArtifact>, WyrdError> {
        let mut uploaded = HashMap::new();
        let mut query = RunFilesQuery {
            limit: Some(200),
            ..RunFilesQuery::default()
        };
        loop {
            let page = self.list_files(run_id, &query).await?;
            for file in page.items {
                if let Some(storage_path) = file_storage_paths
                    .get(&file.path)
                    .or_else(|| file_storage_paths.get(&file.output_path))
                {
                    uploaded.insert(
                        file.path,
                        UploadedArtifact {
                            sha256: file.sha256,
                            card: file.artifact,
                            storage_path: storage_path.clone(),
                        },
                    );
                }
            }
            match page.next_cursor {
                Some(cursor) => query.cursor = Some(cursor),
                None => break,
            }
        }
        Ok(uploaded)
    }

    /// Read one Run in full. A started Run becomes readable shortly after
    /// its start is accepted.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown or
    /// unreadable Run, or one whose start is not yet readable.
    pub async fn get_run(&self, run_id: &RunId) -> Result<RunRecord, WyrdError> {
        self.get(&run_path(run_id, "")).await
    }

    /// Search the Runs the caller may read; every filter given must hold.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a query or cursor the
    /// contract refuses.
    pub async fn search_runs(&self, query: &RunQuery) -> Result<Page<RunSummary>, WyrdError> {
        query.validate()?;
        self.post(&format!("{RUNS}/search"), query).await
    }

    /// Read one page of a metric's recorded samples, oldest step first.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown or
    /// unreadable Run and `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid
    /// context, cursor, or page size.
    pub async fn get_metric_history(
        &self,
        run_id: &RunId,
        name: &str,
        query: &MetricHistoryQuery,
    ) -> Result<Page<MetricPoint>, WyrdError> {
        let metric = format!("/metrics/{}", urlencoding::encode(name));
        self.get(&with_query(&run_path(run_id, &metric), query))
            .await
    }

    /// Read one page of a Run's named Artifact outputs.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown or
    /// unreadable Run and `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid
    /// path, cursor, or page size.
    pub async fn list_artifacts(
        &self,
        run_id: &RunId,
        query: &RunArtifactsQuery,
    ) -> Result<Page<RunArtifact>, WyrdError> {
        self.get(&with_query(&run_path(run_id, "/artifacts"), query))
            .await
    }

    /// Read one page of the stored files of a Run's current file outputs.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown or
    /// unreadable Run and `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid
    /// cursor or page size.
    pub async fn list_files(
        &self,
        run_id: &RunId,
        query: &RunFilesQuery,
    ) -> Result<Page<RunFile>, WyrdError> {
        self.get(&with_query(&run_path(run_id, "/files"), query))
            .await
    }

    /// Download and verify the Artifact a Run recorded at the logical `path`
    /// into the directory `destination`: the path's current selection, or
    /// with `artifact`, that exact earlier or current snapshot of it. A file
    /// keeps its basename and a directory its relative paths; an existing
    /// `destination` is replaced only after every file verifies. Nothing is
    /// recorded on the Run.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown or
    /// unreadable Run, `WYRD_EXPERIMENT_422_INVALID_INPUT` for a path the
    /// Run has no file output at, a native table output, or an `artifact` it
    /// never recorded there, and the Cards download's authorization, transfer
    /// and integrity errors.
    pub async fn download_artifact(
        &self,
        run_id: &RunId,
        path: &str,
        destination: impl AsRef<std::path::Path>,
        artifact: Option<&CardRef>,
    ) -> Result<DownloadOutcome, WyrdError> {
        let cards = crate::cards::Cards::connect_with(&self.client).await?;
        let wanted_uid = match artifact {
            None => None,
            Some(wanted) => match &wanted.uid {
                Some(uid) => Some(uid.clone()),
                None => Some(
                    cards
                        .get(CardSelector::exact(wanted.clone()))
                        .await?
                        .metadata
                        .uid
                        .ok_or_else(|| WyrdError::internal("resolved Artifact Card has no UID"))?,
                ),
            },
        };
        let uid = self
            .recorded_artifact_uid(&cards, run_id, path, artifact, wanted_uid.as_ref())
            .await?;
        cards
            .download_card_artifacts(&uid, destination.as_ref())
            .await
    }

    /// The owning Artifact Card UID a Run recorded at `path` (single file or
    /// directory prefix): its current one, or the one matching `wanted_uid`.
    ///
    /// # Errors
    /// As [`Self::download_artifact`], for the selection.
    async fn recorded_artifact_uid(
        &self,
        cards: &crate::cards::Cards,
        run_id: &RunId,
        path: &str,
        artifact: Option<&CardRef>,
        wanted_uid: Option<&CardUid>,
    ) -> Result<CardUid, WyrdError> {
        let mut query = RunArtifactsQuery {
            path: path.to_owned(),
            history: artifact.is_some(),
            cursor: None,
            limit: Some(200),
        };
        let dir_prefix = format!("{path}/");
        let mut found_path = false;
        let mut found_table = false;
        let mut prefix_counts: std::collections::HashMap<CardUid, (usize, bool)> =
            std::collections::HashMap::new();
        let mut prefix_order: Vec<CardUid> = Vec::new();
        loop {
            let page = self.list_artifacts(run_id, &query).await?;
            for item in &page.items {
                let item_path = item.path();
                let is_exact = item_path == path;
                let suffix = item_path.strip_prefix(&dir_prefix);
                if !is_exact && suffix.is_none() {
                    continue;
                }
                match item {
                    RunArtifact::Table { .. } => {
                        if is_exact {
                            found_table = true;
                        }
                    }
                    RunArtifact::File {
                        storage_path,
                        current,
                        ..
                    } => {
                        let Some(uid) = card_uid_from_storage_path(storage_path) else {
                            continue;
                        };
                        let chosen = match wanted_uid {
                            None => *current,
                            Some(wanted) => &uid == wanted,
                        };
                        if is_exact {
                            found_path = true;
                            if chosen {
                                return Ok(uid);
                            }
                        } else if let Some(rest) = suffix
                            && chosen
                        {
                            let nested = rest.contains('/');
                            let entry = prefix_counts.entry(uid.clone()).or_insert_with(|| {
                                prefix_order.push(uid.clone());
                                (0, false)
                            });
                            entry.0 += 1;
                            entry.1 |= nested;
                        }
                    }
                }
            }
            match page.next_cursor {
                Some(cursor) => query.cursor = Some(cursor),
                None => break,
            }
        }
        // A directory output logged at `path` records its files beneath `path/`.
        // Distinguish a directory collection from an unrelated single file like
        // `notes/summary.txt` when the caller asks for prefix `notes`: a
        // directory collection either holds multiple files / nested subpaths
        // under one Artifact Card, matches an explicit `artifact` reference,
        // or its Card name equals `artifact_name(run_id, path)`.
        let expected_dir_name = publish::artifact_name(run_id, path);
        for uid in prefix_order {
            if let Some(&(count, nested)) = prefix_counts.get(&uid) {
                if count > 1 || nested || wanted_uid == Some(&uid) {
                    return Ok(uid);
                }
                if let Ok(card) = cards
                    .get(CardSelector::uid(
                        wyrd_spec::envelope::CardKind::Artifact,
                        uid.clone(),
                    ))
                    .await
                    && card.metadata.name == expected_dir_name
                {
                    return Ok(uid);
                }
            }
        }
        Err(match (found_path, found_table, artifact) {
            (true, _, Some(wanted)) => WyrdError::experiment_invalid_input(
                "artifact",
                format!("{wanted} is not an output this Run recorded at {path}"),
            ),
            (false, true, _) => WyrdError::experiment_invalid_input(
                "path",
                format!(
                    "{path} is a native table output; query it through Bifrost rather than downloading it"
                ),
            ),
            _ => WyrdError::experiment_invalid_input(
                "path",
                format!("this Run recorded no output at {path}"),
            ),
        })
    }

    /// The recording handle of the Run `summary` describes, seeded with
    /// `state` (empty on fresh start, restored on resume) and `hardware`.
    fn recording(
        &self,
        summary: &RunSummary,
        state: ResumeState,
        hardware: Option<HardwareRecording>,
    ) -> ExperimentRun {
        ExperimentRun::open(
            Arc::clone(&self.client),
            summary,
            DELIVERY_INTERVAL,
            QUEUE_CAPACITY,
            state,
            hardware,
        )
    }

    /// POST `body` to `path` and decode the response.
    async fn post<S, D>(&self, path: &str, body: &S) -> Result<D, WyrdError>
    where
        S: Serialize + Sync,
        D: DeserializeOwned,
    {
        self.client
            .http
            .request_json(Method::POST, path, Some(body))
            .await
    }

    /// GET `path` and decode the response.
    async fn get<D: DeserializeOwned>(&self, path: &str) -> Result<D, WyrdError> {
        self.client
            .http
            .request_json(Method::GET, path, None::<&()>)
            .await
    }
}

/// Parse the owning Card UID from a tenant-scoped object path
/// `<tenant_id>/cards/<card_uid>/<relative_path>`.
fn card_uid_from_storage_path(storage_path: &str) -> Option<CardUid> {
    let mut parts = storage_path.split('/');
    let _tenant = parts.next()?;
    if parts.next()? != "cards" {
        return None;
    }
    let uid = parts.next()?;
    let _rel = parts.next()?;
    CardUid::new(uid).ok()
}

/// Path of `run_id`'s resource followed by `suffix`.
fn run_path(run_id: &RunId, suffix: &str) -> String {
    format!("{RUNS}/{}{suffix}", urlencoding::encode(run_id.as_str()))
}

/// `path` with `query` appended as a URL query string.
fn with_query<Q: Serialize>(path: &str, query: &Q) -> String {
    let query =
        serde_urlencoded::to_string(query).expect("a query of optional scalars always URL-encodes");
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
}

/// A validated request to start one fresh Run, built with
/// [`StartRun::builder`] or [`StartRun::exact`].
#[derive(Debug, Clone)]
pub struct StartRun {
    /// The request sent to the server, carrying this start's retry identity.
    request: StartRunRequest,
    /// Whether the started handle samples its producer's hardware.
    record_hardware: bool,
}

impl StartRun {
    /// Begin a start in the latest Active Experiment named `experiment`; a
    /// minimal Experiment is declared when none exists.
    pub fn builder(experiment: impl Into<String>) -> StartRunBuilder {
        StartRunBuilder::new(Target::Name(experiment.into()))
    }

    /// Begin a start in exactly `experiment`, which is never created or
    /// retargeted.
    pub fn exact(experiment: CardRef) -> StartRunBuilder {
        StartRunBuilder::new(Target::Exact(experiment))
    }
}

/// The Experiment a builder was opened for, validated at build.
#[derive(Debug, Clone)]
enum Target {
    /// An Experiment name not yet checked.
    Name(String),
    /// One exact Experiment reference.
    Exact(CardRef),
}

/// Consuming builder of a [`StartRun`].
#[derive(Debug, Clone)]
#[must_use]
pub struct StartRunBuilder {
    /// The Experiment the Run starts in.
    target: Target,
    /// Display and search name of the Run.
    run_name: Option<String>,
    /// Run description.
    description: Option<String>,
    /// Run labels as authored, validated at build.
    labels: Vec<(String, String)>,
    /// Active parent Run.
    parent_run_id: Option<RunId>,
    /// Producing source provenance.
    source: Option<ExperimentSource>,
    /// Whether the started handle samples its producer's hardware.
    record_hardware: bool,
}

impl StartRunBuilder {
    /// A builder for `target` with nothing else set.
    const fn new(target: Target) -> Self {
        Self {
            target,
            run_name: None,
            description: None,
            labels: Vec::new(),
            parent_run_id: None,
            source: None,
            record_hardware: false,
        }
    }

    /// Name the Run for display and search; the name is not its identity.
    pub fn run_name(mut self, run_name: impl Into<String>) -> Self {
        self.run_name = Some(run_name.into());
        self
    }

    /// Describe the Run.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Label the Run.
    pub fn label(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.labels.push((key.into(), value.into()));
        self
    }

    /// Start the Run as a child of the running Run `parent` in the same
    /// exact Experiment.
    pub fn parent(mut self, parent: RunId) -> Self {
        self.parent_run_id = Some(parent);
        self
    }

    /// Record where the producing code came from.
    pub fn source(mut self, source: ExperimentSource) -> Self {
        self.source = Some(source);
        self
    }

    /// Sample the producing host's and process's hardware while the Run
    /// records, off by default. The sampler runs beside the handle; ending
    /// the handle takes a final sample before the drain, and dropping it
    /// stops the sampler at once, losing queued samples as it loses every
    /// queued record.
    pub const fn record_hardware(mut self, record: bool) -> Self {
        self.record_hardware = record;
        self
    }

    /// Validate the start and mint its retry identity.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when the Experiment name,
    /// Run name, description, a label, or the source violates the contract.
    pub fn build(self) -> Result<StartRun, WyrdError> {
        let experiment = match self.target {
            Target::Name(name) => {
                ExperimentSelector::Name(CardName::new(&name).map_err(|error| {
                    WyrdError::experiment_invalid_input("experiment", error.to_string())
                })?)
            }
            Target::Exact(card) => ExperimentSelector::Exact(card),
        };
        let mut labels = Labels::new();
        for (key, value) in &self.labels {
            let (key, value) = label(key, value)?;
            labels.insert(key, value);
        }
        let request = StartRunRequest {
            idempotency_key: Uuid::now_v7(),
            experiment,
            run_name: self.run_name,
            description: self.description,
            labels,
            parent_run_id: self.parent_run_id,
            source: self.source,
        };
        request.validate()?;
        Ok(StartRun {
            request,
            record_hardware: self.record_hardware,
        })
    }
}

/// Options of one resumed recording handle; they configure the handle, not
/// the Run.
#[derive(Debug, Clone, Copy, Default)]
#[must_use]
pub struct ResumeRun {
    /// Whether the resumed handle samples its producer's hardware.
    record_hardware: bool,
}

impl ResumeRun {
    /// Sample this handle's producer hardware, off by default, as
    /// [`StartRunBuilder::record_hardware`] does.
    pub const fn record_hardware(mut self, record: bool) -> Self {
        self.record_hardware = record;
        self
    }
}

/// Validate one user-authored label.
fn label(key: &str, value: &str) -> Result<(LabelKey, LabelValue), WyrdError> {
    let invalid = |error: &dyn std::fmt::Display| {
        WyrdError::experiment_invalid_input(format!("labels.{key}"), error.to_string())
    };
    Ok((
        LabelKey::new_user(key).map_err(|error| invalid(&error))?,
        LabelValue::new_user(value).map_err(|error| invalid(&error))?,
    ))
}

/// One uploaded file snapshot remembered by an [`ExperimentRun`] handle so
/// unchanged repeats avoid re-uploading and re-enqueuing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UploadedArtifact {
    /// Lowercase hex SHA-256 of the uploaded bytes.
    pub(super) sha256: String,
    /// Exact Artifact Card returned when published or restored on resume.
    pub(super) card: CardRef,
    /// Physical tenant-scoped storage path in `bifrost.storage.objects`.
    pub(super) storage_path: String,
}

/// Client-side state seeded into an [`ExperimentRun`] handle on resume.
#[derive(Default)]
struct ResumeState {
    /// Accepted parameter values read back from the Run.
    parameters: HashMap<String, ParameterValue>,
    /// Current uploaded file references read back from the Run.
    uploaded: HashMap<String, UploadedArtifact>,
    /// Bound native table outputs read back from the Run.
    bound_tables: BTreeMap<String, RunTableOutput>,
}

/// The recording handle of one running Run.
///
/// Logging calls are synchronous and fallible: each validates its records
/// and adds them to a bounded local queue that a background task delivers
/// every interval. Only [`Self::end`] awaits delivery. Dropping the handle
/// stops delivery without blocking and without ending the Run: queued
/// records are lost and the Run stays resumable.
pub struct ExperimentRun {
    /// Identity of the Run being recorded.
    run_id: RunId,
    /// Exact Experiment the Run belongs to.
    experiment_ref: CardRef,
    /// Name the Run was started with.
    run_name: Option<String>,
    /// Status the server reported when this handle was opened.
    status: RunStatus,
    /// Client the final end is sent through.
    client: Arc<WyrdClient>,
    /// Queue shared with the delivery task.
    writer: Arc<Writer>,
    /// The delivery task, taken by `end`.
    delivery: Option<JoinHandle<()>>,
    /// Native table outputs, held across one `log_table` call at a time.
    outputs: tokio::sync::Mutex<Outputs>,
    /// Uploaded file snapshots remembered by Run-relative logical path.
    uploaded: Mutex<HashMap<String, UploadedArtifact>>,
    /// Complete immutable `(relative_path, storage_path)` inventories for
    /// Artifact Cards published by this handle, keyed by `CardUid`.
    uploaded_cards: Mutex<HashMap<CardUid, Vec<(String, String)>>>,
    /// The registry handle outputs publish through, connected on first use.
    cards: tokio::sync::OnceCell<crate::cards::Cards>,
    /// The hardware sampler task and its stop signal, when this handle
    /// samples hardware; taken by `end`.
    sampler: Option<(JoinHandle<()>, CancellationToken)>,
}

/// The native table outputs one Run handle bound.
#[derive(Default)]
struct Outputs {
    /// The Bifrost writer, connected by the first output.
    bifrost: Option<Bifrost>,
    /// Bound outputs by logical name.
    bound: BTreeMap<String, RunTableOutput>,
    /// The last Run sequence that accepted an output registration; rows
    /// written next are stamped with it.
    sequence: i64,
}

/// The Bifrost table of output `output` of the Experiment named
/// `experiment`: both names, readable, then a digest of the pair, so distinct
/// pairs never share a table and the name stays within 63 characters.
fn destination(experiment: &str, output: &str) -> String {
    let digest = hex::encode(Sha256::digest(format!("{experiment}/{output}")));
    let mut readable = format!("{experiment}_{output}").replace('-', "_");
    readable.truncate(54);
    format!("bifrost.datasets.{readable}_{}", &digest[..8])
}

impl Debug for ExperimentRun {
    /// Prints the Run's identity without its client.
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("ExperimentRun")
            .field("run_id", &self.run_id)
            .field("experiment_ref", &self.experiment_ref)
            .finish_non_exhaustive()
    }
}

impl Drop for ExperimentRun {
    /// Stop periodic delivery and hardware sampling without waiting for
    /// either.
    fn drop(&mut self) {
        if let Some(delivery) = &self.delivery {
            delivery.abort();
        }
        if let Some((sampler, _)) = &self.sampler {
            sampler.abort();
        }
    }
}

impl ExperimentRun {
    /// Open the handle of the Run `summary` describes and spawn its delivery
    /// task on the current Tokio runtime; `resumed` when an earlier handle
    /// may have bound table outputs. With `hardware`, the Run's recorded
    /// hardware state, a sampler task also starts, keeping that state's
    /// limitations.
    fn open(
        client: Arc<WyrdClient>,
        summary: &RunSummary,
        interval: Duration,
        capacity: usize,
        state: ResumeState,
        hardware: Option<HardwareRecording>,
    ) -> Self {
        let writer = Arc::new(Writer::with_parameters(capacity, state.parameters));
        let delivery = tokio::spawn(Arc::clone(&writer).deliver(
            Arc::clone(&client),
            run_path(&summary.run_id, "/records"),
            interval,
        ));
        let sampler = hardware.map(|recorded| {
            let stop = CancellationToken::new();
            let writer = Arc::clone(&writer);
            let signal = stop.clone();
            let task = tokio::spawn(async move {
                match tokio::task::spawn_blocking(|| hardware::Sampler::new(recorded)).await {
                    Ok(sampler) => sampler.run(writer, signal).await,
                    Err(error) => tracing::warn!(%error, "the hardware sampler did not start"),
                }
            });
            (task, stop)
        });
        Self {
            run_id: summary.run_id.clone(),
            experiment_ref: summary.experiment_ref.clone(),
            run_name: summary.run_name.clone(),
            status: summary.status,
            client,
            writer,
            delivery: Some(delivery),
            outputs: tokio::sync::Mutex::new(Outputs {
                bound: state.bound_tables,
                ..Outputs::default()
            }),
            uploaded: Mutex::new(state.uploaded),
            uploaded_cards: Mutex::new(HashMap::new()),
            cards: tokio::sync::OnceCell::new(),
            sampler,
        }
    }

    /// Deliver this Run's table outputs through `bifrost` instead of a writer
    /// connected on first use, so a harness can observe or fault the exact
    /// ingest seam every output batch crosses.
    #[cfg(feature = "internal")]
    #[must_use]
    pub fn with_bifrost(mut self, bifrost: Bifrost) -> Self {
        self.outputs.get_mut().bifrost = Some(bifrost);
        self
    }

    /// Identity of this Run.
    #[must_use]
    pub const fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Exact Experiment this Run belongs to.
    #[must_use]
    pub const fn experiment_ref(&self) -> &CardRef {
        &self.experiment_ref
    }

    /// Name the Run was started with, `None` when it has none.
    #[must_use]
    pub fn run_name(&self) -> Option<&str> {
        self.run_name.as_deref()
    }

    /// The tracking client this handle records through, so a projection
    /// that keeps no handle after [`Self::end`] can still repeat the end
    /// request, whose same-status replay the server owns.
    #[must_use]
    pub fn experiments(&self) -> Experiments {
        Experiments {
            client: Arc::clone(&self.client),
        }
    }

    /// Status of the Run when this handle was opened. A handle records only
    /// a running Run, and [`Self::end`] consumes it.
    #[must_use]
    pub const fn status(&self) -> RunStatus {
        self.status
    }

    /// Queue one metric sample, stamping the current time when it carries
    /// no observation timestamp.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid sample,
    /// `WYRD_CLIENT_429_QUEUE_FULL` when the queue is full, or the error that
    /// stopped an earlier delivery.
    pub fn log_metric(&self, metric: Metric) -> Result<(), WyrdError> {
        metric.validate()?;
        self.queue_metrics(vec![metric])
    }

    /// Queue metric samples in order; all are queued or none. The caller
    /// keeps its batch: it is copied once every sample has passed validation.
    ///
    /// # Errors
    /// As [`Self::log_metric`].
    pub fn log_metrics(&self, metrics: &[Metric]) -> Result<(), WyrdError> {
        metrics.iter().try_for_each(Metric::validate)?;
        self.queue_metrics(metrics.to_vec())
    }

    /// Queue the validated samples `metrics`, stamping the current time on
    /// each that carries no observation timestamp.
    ///
    /// # Errors
    /// Returns the queue's own refusals.
    fn queue_metrics(&self, metrics: Vec<Metric>) -> Result<(), WyrdError> {
        let now = Utc::now();
        let metrics: Vec<Metric> = metrics
            .into_iter()
            .map(|metric| match metric.timestamp() {
                Some(_) => metric,
                None => metric.with_timestamp(now),
            })
            .collect();
        self.writer.enqueue(metrics.len(), |queue| {
            queue.metrics.extend(metrics);
            Ok(())
        })
    }

    /// Queue one parameter. Its first typed value is fixed for this handle:
    /// repeating the exact same typed value succeeds without enqueueing again,
    /// and a different value fails locally with
    /// `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` before enqueueing.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid parameter,
    /// `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` when the name was already
    /// logged with a different typed value, `WYRD_CLIENT_429_QUEUE_FULL` when
    /// the queue is full, or the error that stopped an earlier delivery.
    pub fn log_parameter(&self, parameter: Parameter) -> Result<(), WyrdError> {
        self.log_parameters(std::slice::from_ref(&parameter))
    }

    /// Queue parameters atomically: every parameter is validated against both
    /// remembered values and earlier entries in `parameters` before the cache
    /// or queue changes. Identical typed repeats are skipped without
    /// enqueueing; a conflict or queue refusal leaves both cache and queue
    /// unchanged.
    ///
    /// # Errors
    /// As [`Self::log_parameter`].
    pub fn log_parameters(&self, parameters: &[Parameter]) -> Result<(), WyrdError> {
        parameters.iter().try_for_each(Parameter::validate)?;
        self.writer.enqueue_parameters(parameters)
    }

    /// Queue one label; a repeated key replaces its current value.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for a reserved key or a
    /// refused value, `WYRD_CLIENT_429_QUEUE_FULL` when the queue is full, or
    /// the error that stopped an earlier delivery.
    pub fn set_label(&self, key: &str, value: &str) -> Result<(), WyrdError> {
        let (key, value) = label(key, value)?;
        self.writer.enqueue(1, |queue| {
            queue.labels.insert(key, value);
            Ok(())
        })
    }

    /// Queue several labels; all are queued or none. A repeated key
    /// replaces its current value.
    ///
    /// # Errors
    /// As [`Self::set_label`].
    pub fn set_labels<K: AsRef<str>, V: AsRef<str>>(
        &self,
        labels: impl IntoIterator<Item = (K, V)>,
    ) -> Result<(), WyrdError> {
        let labels = labels
            .into_iter()
            .map(|(key, value)| label(key.as_ref(), value.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        self.writer.enqueue(labels.len(), |queue| {
            queue.labels.extend(labels);
            Ok(())
        })
    }

    /// Queue a new description; `None` clears it.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an empty or oversized
    /// description, `WYRD_CLIENT_429_QUEUE_FULL` when the queue is full, or
    /// the error that stopped an earlier delivery.
    pub fn set_description(&self, description: Option<String>) -> Result<(), WyrdError> {
        let description = DescriptionChange::from(description);
        description.validate()?;
        self.writer.enqueue(1, |queue| {
            queue.description = description;
            Ok(())
        })
    }

    /// Append `data` to the Run's native table output `name` and return the
    /// Bifrost table it lands in: [`Self::log_table_batches`] of one batch.
    ///
    /// # Errors
    /// As [`Self::log_table_batches`].
    pub async fn log_table(
        &self,
        name: &str,
        data: &RecordBatch,
        layout: Option<PhysicalLayoutWire>,
    ) -> Result<RunTableOutput, WyrdError> {
        self.log_table_batches(name, data.schema(), [Ok(data.clone())], layout)
            .await
    }

    /// Append the batches of one Arrow IPC stream to the table output `name`,
    /// decoding them one at a time: [`Self::log_table_batches`] of the
    /// stream's schema and batches, each first cast to `schema` when given.
    /// The call owns `ipc`, so each batch is decoded and cast on the
    /// blocking pool rather than an async worker.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` when `ipc` is not an Arrow
    /// IPC stream, a batch does not decode, or `schema` does not name the
    /// stream's columns in order or a value does not cast to it; otherwise as
    /// [`Self::log_table_batches`].
    pub async fn log_table_ipc(
        &self,
        name: &str,
        ipc: Vec<u8>,
        schema: Option<SchemaRef>,
        layout: Option<PhysicalLayoutWire>,
    ) -> Result<RunTableOutput, WyrdError> {
        let reader = StreamReader::try_new(std::io::Cursor::new(ipc), None)
            .map_err(|error| table::invalid(error.to_string()))?;
        let source = reader.schema();
        let target = match schema {
            Some(schema) => {
                table::cast_schema(&source, &schema)?;
                schema
            }
            None => source,
        };
        let cast = Arc::clone(&target);
        let batches = reader.map(move |batch| {
            let batch = batch.map_err(|error| table::invalid(error.to_string()))?;
            table::cast_batch(&batch, &cast)
        });
        self.log_table_batches(name, target, batches, layout).await
    }

    /// Append every batch of `batches`, in order and all of `schema`, to the
    /// Run's native table output `name` as one call, and return the Bifrost
    /// table it lands in.
    ///
    /// The first call for `name` registers one table per Experiment name and
    /// output name, `bifrost.datasets.<experiment>_<name>_<digest>`, from
    /// `schema` plus the Run identity columns, and binds it to the Run; every
    /// Run and version of the Experiment reuses it. `layout` is the table's
    /// physical layout on first registration; Bloom filters on the Experiment
    /// and Run identity columns are always added to it. Every row is stamped
    /// with that identity and the Run sequence. Each batch is pulled from
    /// `batches` and stamped on the runtime's blocking pool, so producing,
    /// decoding or casting a batch never occupies an async worker. Rows are sent in frames the
    /// Bifrost writer bounds, and each frame's rows are recorded as accepted
    /// once Bifrost has made them durable, before the next is sent. With no
    /// rows at all the output is bound without rows. Each call is a new
    /// append, and is not atomic: rows accepted before a failure stay.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid output name
    /// or a column that collides with a Run identity column, Bifrost's stable
    /// error for a schema, layout or batch the destination refuses, the error
    /// of a batch `batches` could not produce, and the error of a failed
    /// delivery. A refusal before any row of this call was accepted inserts
    /// nothing and the Run keeps recording. A recording batch the server
    /// deferred is sent again first; a retryable error that defers it again
    /// returns before anything of this call is written, and the Run keeps
    /// recording. Once any row of this call may be durable, every later
    /// failure, a delivery whose outcome is unknown, rows written but not
    /// recorded as accepted, and dropping the call before it returns all stop
    /// the Run's recording, so the Run cannot end as if it succeeded.
    ///
    /// # Panics
    /// Never: a bound output always has the Bifrost writer that registered it.
    pub async fn log_table_batches<I>(
        &self,
        name: &str,
        schema: SchemaRef,
        batches: I,
        layout: Option<PhysicalLayoutWire>,
    ) -> Result<RunTableOutput, WyrdError>
    where
        I: IntoIterator<Item = Result<RecordBatch, WyrdError>>,
        I::IntoIter: Send + 'static,
    {
        validate_table_output_name(name)?;
        for column in TABLE_OUTPUT_IDENTITY_COLUMNS {
            if schema.field_with_name(column).is_ok() {
                return Err(WyrdError::experiment_invalid_input(
                    "data",
                    format!("column {column} is the Run identity every output row carries"),
                ));
            }
        }
        let mut outputs = self.outputs.lock().await;
        if let Some(error) = self.writer.lock().failed.clone() {
            return Err(error);
        }
        // The output registration below is a recording request of this Run, so
        // a deferred batch is settled first and periodic delivery waits.
        let mut sending = self.writer.sending.lock().await;
        self.writer
            .settle(
                &self.client,
                &run_path(&self.run_id, "/records"),
                &mut sending,
            )
            .await?;
        let output = if let Some(output) = outputs.bound.get(name).cloned() {
            if layout.is_some() {
                // Registration is idempotent, so restating a definition checks it.
                self.register_output(&mut outputs, name, &schema, layout)
                    .await?;
            } else {
                self.connected(&mut outputs).await?;
            }
            output
        } else {
            let output = self
                .register_output(&mut outputs, name, &schema, layout)
                .await?;
            outputs.sequence = self.report_table(&output).await?;
            outputs.bound.insert(name.to_owned(), output.clone());
            output
        };
        let mut call = TableCall {
            writer: &self.writer,
            accepted: false,
            sending: false,
            returned: false,
        };
        let identity = self.identity()?;
        let mut source = batches.into_iter();
        loop {
            let sequence = outputs.sequence;
            let stamp = Arc::clone(&identity);
            let pulled = tokio::task::spawn_blocking(move || {
                let batch = source
                    .next()
                    .map(|batch| batch.and_then(|batch| stamped(&stamp, &batch, sequence)));
                (source, batch)
            })
            .await;
            let batch = match pulled {
                Ok((rest, batch)) => {
                    source = rest;
                    batch
                }
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(error) => {
                    return Err(call.stop(WyrdError::internal(format!(
                        "a table batch could not be prepared: {error}"
                    ))));
                }
            };
            let batch = match batch {
                None => break,
                Some(Ok(batch)) => batch,
                Some(Err(error)) => return Err(call.stop(error)),
            };
            let rows = batch.num_rows();
            let mut offset = 0;
            while offset < rows {
                let bifrost = outputs
                    .bifrost
                    .as_ref()
                    .expect("a bound output has its Bifrost writer");
                call.sending = true;
                let written = match bifrost
                    .write_leading(&output.table_name, &batch.slice(offset, rows - offset))
                    .await
                {
                    Ok(written) => written,
                    Err(error) => {
                        let error = WyrdError::from(error);
                        // A definitive refusal accepted nothing of this frame.
                        call.sending = !refused(&error);
                        return Err(call.stop(error));
                    }
                };
                call.accepted = true;
                offset += written;
                call.sending = false;
            }
        }
        call.returned = true;
        Ok(output)
    }

    /// Register the destination of output `name` from `schema`, which names
    /// no Run identity column.
    ///
    /// # Errors
    /// As [`Self::log_table_batches`], for registration.
    async fn register_output(
        &self,
        outputs: &mut Outputs,
        name: &str,
        schema: &SchemaRef,
        layout: Option<PhysicalLayoutWire>,
    ) -> Result<RunTableOutput, WyrdError> {
        let mut fields = schema.fields().to_vec();
        for column in TABLE_OUTPUT_IDENTITY_COLUMNS {
            let kind = if column == "run_sequence" {
                DataType::Int64
            } else {
                DataType::Utf8
            };
            fields.push(Arc::new(Field::new(column, kind, false)));
        }
        let mut layout = layout.unwrap_or(PhysicalLayoutWire {
            time_column: None,
            partition_by: Vec::new(),
            sort_keys: Vec::new(),
            bloom_columns: Vec::new(),
        });
        let mut blooms: Vec<String> = IDENTITY_BLOOMS
            .iter()
            .map(|&column| column.to_owned())
            .collect();
        blooms.extend(
            layout
                .bloom_columns
                .drain(..)
                .filter(|column| !IDENTITY_BLOOMS.contains(&column.as_str())),
        );
        layout.bloom_columns = blooms;
        let table_name = destination(self.experiment_ref.name.as_str(), name);
        let config = TableConfig::from_arrow(&table_name, Arc::new(Schema::new(fields)))?
            .with_layout(layout);
        let bifrost = self.connected(outputs).await?;
        bifrost.bind_table(config).await?;
        bifrost.register().await?;
        let table_uid = bifrost
            .table()
            .and_then(|table| table.resolved().map(|resolved| resolved.table_uid.clone()))
            .ok_or_else(|| WyrdError::internal("a registered output table has no identity"))?;
        Ok(RunTableOutput {
            name: name.to_owned(),
            table_uid,
            table_name,
        })
    }

    /// The Bifrost writer of `outputs`, connected on first use.
    ///
    /// # Errors
    /// Returns the connection failure.
    async fn connected<'o>(&self, outputs: &'o mut Outputs) -> Result<&'o Bifrost, WyrdError> {
        if outputs.bifrost.is_none() {
            outputs.bifrost =
                Some(Bifrost::connect_with(&self.client, BifrostOptions::default()).await?);
        }
        Ok(outputs
            .bifrost
            .as_ref()
            .expect("the Bifrost writer was just connected"))
    }

    /// Record the native table reference `output` in `experiments.artifacts`
    /// and return the sequence the Run accepted it at. The caller holds the
    /// writer's sending slot with no batch deferred.
    ///
    /// # Errors
    /// Returns the server's stable refusal of the record.
    async fn report_table(&self, output: &RunTableOutput) -> Result<i64, WyrdError> {
        let mut request = RecordRunRequest::new(Uuid::now_v7());
        request.artifacts.push(RecordArtifact::Table {
            path: output.name.clone(),
            table_uid: output.table_uid.clone(),
            table_name: output.table_name.clone(),
        });
        let response: RecordRunResponse = self
            .client
            .http
            .request_json(
                Method::POST,
                &run_path(&self.run_id, "/records"),
                Some(&request),
            )
            .await?;
        Ok(response.sequence)
    }

    /// The Run identity columns and values every output row is stamped with.
    ///
    /// # Errors
    /// Returns an internal error when the Experiment reference has no UID.
    fn identity(&self) -> Result<Arc<[(&'static str, String)]>, WyrdError> {
        let uid = self
            .experiment_ref
            .uid
            .as_ref()
            .ok_or_else(|| WyrdError::internal("a started Run names its Experiment UID"))?
            .to_string();
        Ok(Arc::new([
            ("experiment_card_uid", uid),
            ("experiment_name", self.experiment_ref.name.to_string()),
            (
                "experiment_version",
                self.experiment_ref.version.to_string(),
            ),
            ("run_id", self.run_id.to_string()),
        ]))
    }

    /// Deliver every queued record, then end the Run with `status`.
    ///
    /// Ending again with the status a Run already has succeeds.
    ///
    /// # Errors
    /// Returns the error of a failed delivery, in which case the Run is not
    /// ended and stays resumable, or the server's stable error when the end
    /// itself is refused.
    pub async fn end(mut self, status: RunStatus) -> Result<RunSummary, WyrdError> {
        let request = EndRunRequest {
            idempotency_key: Uuid::now_v7(),
            status,
        };
        request.validate()?;
        if let Some((sampler, stop)) = self.sampler.take() {
            stop.cancel();
            if let Err(error) = sampler.await {
                tracing::warn!(%error, "the hardware sampler stopped before its final sample");
            }
        }
        self.writer.lock().closing = true;
        self.writer.wake.notify_one();
        if let Some(delivery) = self.delivery.take() {
            delivery.await.map_err(|error| WyrdError::Internal {
                message: format!("experiment delivery task stopped: {error}"),
                details: serde_json::json!({}),
            })?;
        }
        if let Some(error) = self.writer.lock().failed.clone() {
            return Err(error);
        }
        self.client
            .http
            .request_json(
                Method::POST,
                &run_path(&self.run_id, "/end"),
                Some(&request),
            )
            .await
    }
}

/// Records accepted locally and not yet acknowledged by the server.
#[derive(Default)]
struct Queue {
    /// Queued metric samples, in logging order.
    metrics: Vec<Metric>,
    /// Queued parameters.
    parameters: Vec<Parameter>,
    /// Accepted typed parameter values remembered by name for local conflict
    /// detection and unchanged-repeat deduplication.
    parameters_seen: HashMap<String, ParameterValue>,
    /// Queued label changes.
    labels: Labels,
    /// Queued description change.
    description: DescriptionChange,
    /// Queued registered Card links.
    cards: Vec<CardRef>,
    /// Queued output artifact references.
    artifacts: Vec<RecordArtifact>,
    /// Queued hardware samples, in observation order.
    hardware: Vec<HardwareMeasurement>,
    /// Queued hardware state, replacing the Run's when delivered.
    hardware_state: Option<HardwareRecording>,
    /// Records of the batch being delivered, which still count against the
    /// writer's capacity until the server accepts them.
    in_flight: usize,
    /// Records held for publications still uploading, counted against the
    /// capacity so the reference of a published Card always queues.
    reserved: usize,
    /// The error that stopped delivery; every later call returns it.
    failed: Option<WyrdError>,
    /// Whether `end` asked for the final drain.
    closing: bool,
}

impl Queue {
    /// Records waiting to be taken into a batch.
    fn waiting(&self) -> usize {
        self.metrics.len()
            + self.parameters.len()
            + self.cards.len()
            + self.artifacts.len()
            + self.labels.len()
            + usize::from(!self.description.is_keep())
            + self.hardware.len()
            + usize::from(self.hardware_state.is_some())
    }

    /// Take the next batch within the server's batch bounds under a fresh
    /// retry identity, or `None` when nothing is queued.
    fn take_batch(&mut self) -> Option<RecordRunRequest> {
        let mut batch = RecordRunRequest::new(Uuid::now_v7());
        batch.cards = drain_front(&mut self.cards, MAX_BATCH_ITEMS);
        batch.artifacts = drain_front(&mut self.artifacts, MAX_BATCH_ITEMS);
        batch.parameters = drain_front(&mut self.parameters, MAX_BATCH_ITEMS);
        batch.description = std::mem::take(&mut self.description);
        while batch.labels.len() < MAX_BATCH_ITEMS
            && let Some((key, value)) = self.labels.pop_first()
        {
            batch.labels.insert(key, value);
        }
        batch.metrics = drain_front(&mut self.metrics, MAX_BATCH_METRICS);
        batch.hardware = self.hardware_state.take();
        batch.hardware_measurements = drain_front(&mut self.hardware, MAX_BATCH_METRICS);
        self.in_flight = batch_len(&batch);
        (!batch.is_empty()).then_some(batch)
    }
}

/// Remove and return at most `max` leading items of `items`.
fn drain_front<T>(items: &mut Vec<T>, max: usize) -> Vec<T> {
    let take = items.len().min(max);
    items.drain(..take).collect()
}

/// Records one batch counts against the queue bound.
fn batch_len(batch: &RecordRunRequest) -> usize {
    batch.metrics.len()
        + batch.parameters.len()
        + batch.cards.len()
        + batch.artifacts.len()
        + batch.labels.len()
        + usize::from(!batch.description.is_keep())
        + batch.hardware_measurements.len()
        + usize::from(batch.hardware.is_some())
}

/// Whether the server deferred a batch that may be sent again unchanged.
fn retryable(error: &WyrdError) -> bool {
    matches!(error.status(), 429 | 502..=504)
}

/// Whether the server definitively refused a request, so none of it was
/// accepted: a client error other than throttling.
fn refused(error: &WyrdError) -> bool {
    (400..500).contains(&error.status()) && error.status() != 429
}

/// `data` with the Run `identity` of every row appended, stamped with the
/// Run `sequence`.
///
/// # Errors
/// Returns an internal error when the stamped columns do not form a batch.
fn stamped(
    identity: &[(&'static str, String)],
    data: &RecordBatch,
    sequence: i64,
) -> Result<RecordBatch, WyrdError> {
    let rows = data.num_rows();
    let schema = data.schema();
    let mut fields = schema.fields().to_vec();
    let mut columns = data.columns().to_vec();
    for (column, value) in identity {
        fields.push(Arc::new(Field::new(*column, DataType::Utf8, false)));
        columns.push(Arc::new(StringArray::from_iter_values(
            std::iter::repeat_n(value.as_str(), rows),
        )));
    }
    fields.push(Arc::new(Field::new("run_sequence", DataType::Int64, false)));
    columns.push(Arc::new(Int64Array::from(vec![sequence; rows])));
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
        .map_err(|error| WyrdError::internal(format!("stamped output rows: {error}")))
}

/// The partial-acceptance state of one logical table-output call, across
/// every batch and frame it sends.
///
/// Dropping a call that may have made rows durable before it returned, as an
/// abandoned or cancelled future does, stops the Run's recording, so a
/// partial call can never end as a successful one.
struct TableCall<'w> {
    /// The Run's writer, whose failure fences recording and `end`.
    writer: &'w Writer,
    /// Whether Bifrost has made any row of this call durable.
    accepted: bool,
    /// Whether a frame is sent or durable but not yet recorded as accepted.
    sending: bool,
    /// Whether the call returned, successfully or through [`Self::stop`].
    returned: bool,
}

impl TableCall<'_> {
    /// Return `error` from the call, first stopping the Run's recording with
    /// it when any row of the call may be durable.
    fn stop(&mut self, error: WyrdError) -> WyrdError {
        if self.accepted || self.sending {
            self.writer
                .lock()
                .failed
                .get_or_insert_with(|| error.clone());
        }
        self.returned = true;
        error
    }
}

impl Drop for TableCall<'_> {
    /// Stop the Run's recording when the call was abandoned after any of its
    /// rows may have become durable.
    fn drop(&mut self) {
        if !self.returned && (self.accepted || self.sending) {
            self.writer.lock().failed.get_or_insert_with(|| {
                WyrdError::internal("a table output call stopped after rows may have been written")
            });
        }
    }
}

/// The bounded queue of one Run and the signal that starts its final drain.
struct Writer {
    /// Queued records and delivery state.
    queue: Mutex<Queue>,
    /// The one recording request in flight or deferred. The server replays
    /// only a Run's last accepted request, so every request of the Run, the
    /// periodic batches and the output reports alike, is sent holding this
    /// and only once no deferred batch is pending.
    sending: tokio::sync::Mutex<Option<RecordRunRequest>>,
    /// Wakes the delivery task for the final drain.
    wake: Notify,
    /// Most records queued or in flight.
    capacity: usize,
}

impl Writer {
    /// An empty writer holding at most `capacity` records.
    #[cfg(test)]
    fn new(capacity: usize) -> Self {
        Self::with_parameters(capacity, HashMap::new())
    }

    /// A writer holding at most `capacity` records, seeded with previously
    /// accepted `parameters`.
    fn with_parameters(capacity: usize, parameters: HashMap<String, ParameterValue>) -> Self {
        Self {
            queue: Mutex::new(Queue {
                parameters_seen: parameters,
                ..Queue::default()
            }),
            sending: tokio::sync::Mutex::new(None),
            wake: Notify::new(),
            capacity,
        }
    }

    /// Lock the queue. A panic while it was held cannot leave it torn: every
    /// mutation is a single push, insert, or assignment.
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Return the error that stopped delivery, when delivery has failed.
    fn check_failed(&self) -> Result<(), WyrdError> {
        if let Some(error) = &self.lock().failed {
            return Err(error.clone());
        }
        Ok(())
    }

    /// Validate `parameters` atomically against remembered values and earlier
    /// items in the same call, then admit and enqueue only genuinely new
    /// parameters. If any check or queue admission fails, both the cache and
    /// queue remain unchanged.
    ///
    /// # Errors
    /// Returns the error that stopped delivery,
    /// `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` when a parameter conflicts with
    /// an accepted or earlier in-call value, or `WYRD_CLIENT_429_QUEUE_FULL`.
    fn enqueue_parameters(&self, parameters: &[Parameter]) -> Result<(), WyrdError> {
        let mut queue = self.lock();
        if let Some(error) = &queue.failed {
            return Err(error.clone());
        }
        let mut in_call: HashMap<&str, &ParameterValue> = HashMap::new();
        let mut to_enqueue: Vec<Parameter> = Vec::new();
        for parameter in parameters {
            let name = parameter.name();
            let value = parameter.value();
            if let Some(existing) = queue.parameters_seen.get(name) {
                if existing != value {
                    return Err(WyrdError::ExperimentParameterConflict {
                        message: format!(
                            "parameter {name} already has a different value on this Run"
                        ),
                        details: serde_json::json!({ "name": name }),
                    });
                }
                continue;
            }
            if let Some(earlier) = in_call.get(name) {
                if *earlier != value {
                    return Err(WyrdError::ExperimentParameterConflict {
                        message: format!(
                            "parameter {name} appears with two different values in one call"
                        ),
                        details: serde_json::json!({ "name": name }),
                    });
                }
                continue;
            }
            in_call.insert(name, value);
            to_enqueue.push(parameter.clone());
        }
        if to_enqueue.is_empty() {
            return Ok(());
        }
        self.admit(&queue, to_enqueue.len())?;
        for parameter in &to_enqueue {
            queue
                .parameters_seen
                .insert(parameter.name().to_owned(), parameter.value().clone());
        }
        queue.parameters.extend(to_enqueue);
        Ok(())
    }

    /// Add `records` records with `add` unless delivery failed, they would
    /// exceed the bound, or `add` refuses them against what the queue
    /// holds, which it must do before it changes the queue. A replaced label
    /// or description counts as new, so the bound is never exceeded.
    fn enqueue(
        &self,
        records: usize,
        add: impl FnOnce(&mut Queue) -> Result<(), WyrdError>,
    ) -> Result<(), WyrdError> {
        let mut queue = self.lock();
        if let Some(error) = &queue.failed {
            return Err(error.clone());
        }
        self.admit(&queue, records)?;
        add(&mut queue)
    }

    /// Refuse `records` more records when they would exceed the bound.
    ///
    /// # Errors
    /// Returns `WYRD_CLIENT_429_QUEUE_FULL`.
    fn admit(&self, queue: &Queue, records: usize) -> Result<(), WyrdError> {
        let held = queue.waiting() + queue.in_flight + queue.reserved;
        if held + records > self.capacity {
            return Err(WyrdError::ClientQueueFull {
                message: "the Run's local queue is full; no record of this call was queued"
                    .to_owned(),
                details: serde_json::json!({ "capacity": self.capacity, "queued": held }),
            });
        }
        Ok(())
    }

    /// Queue hardware `measurements`, all or none, under the bound. Refused
    /// measurements stay in `measurements` for the sampler to account for.
    ///
    /// # Errors
    /// Returns the error that stopped delivery or `WYRD_CLIENT_429_QUEUE_FULL`.
    fn queue_measurements(
        &self,
        measurements: &mut Vec<HardwareMeasurement>,
    ) -> Result<(), WyrdError> {
        if measurements.is_empty() {
            return Ok(());
        }
        self.enqueue(measurements.len(), |queue| {
            queue.hardware.append(measurements);
            Ok(())
        })
    }

    /// Queue the Run's hardware `state`, replacing any queued one. The state
    /// is one replaced record, so it is queued past a full bound, by at most
    /// that one record, and a limitation it carries is never lost to a burst
    /// of accepted metrics; after a failed delivery nothing is queued.
    fn queue_hardware_state(&self, state: HardwareRecording) {
        let mut queue = self.lock();
        if queue.failed.is_none() {
            queue.hardware_state = Some(state);
        }
    }

    /// Hold room for one link or artifact before its Card is published, unless
    /// delivery failed or the queue is full, so publishing never ends in a
    /// published Card whose reference could not queue.
    ///
    /// # Errors
    /// Returns the error that stopped delivery or `WYRD_CLIENT_429_QUEUE_FULL`.
    fn reserve(self: &Arc<Self>) -> Result<Reservation, WyrdError> {
        self.reserve_n(1)
    }

    /// Hold room for `count` records before publication starts.
    ///
    /// # Errors
    /// Returns the error that stopped delivery or `WYRD_CLIENT_429_QUEUE_FULL`.
    fn reserve_n(self: &Arc<Self>, count: usize) -> Result<Reservation, WyrdError> {
        let mut queue = self.lock();
        if let Some(error) = &queue.failed {
            return Err(error.clone());
        }
        self.admit(&queue, count)?;
        queue.reserved += count;
        Ok(Reservation {
            writer: Some(Arc::clone(self)),
            count,
        })
    }

    /// Send the deferred batch again, under its retry identity, so a request
    /// sent after it cannot make it a new operation. Cancel-safe: the batch
    /// leaves the slot only once the server settled it.
    ///
    /// # Errors
    /// Returns the retryable error that defers it again, which leaves it
    /// pending, or the refusal that stops delivery.
    async fn settle(
        &self,
        client: &WyrdClient,
        path: &str,
        sending: &mut Option<RecordRunRequest>,
    ) -> Result<(), WyrdError> {
        // The batch stays in the slot until it settles, so a caller that
        // abandons this future leaves it deferred for the next send.
        let Some(batch) = sending.as_ref() else {
            return Ok(());
        };
        let sent: Result<RecordRunResponse, WyrdError> = client
            .http
            .request_json(Method::POST, path, Some(batch))
            .await;
        match sent {
            Ok(_) => {
                *sending = None;
                self.lock().in_flight = 0;
                Ok(())
            }
            Err(error) if retryable(&error) => Err(error),
            Err(error) => {
                *sending = None;
                self.lock().failed = Some(error.clone());
                Err(error)
            }
        }
    }

    /// Deliver queued batches to `path` every `interval` until the final
    /// drain completes or a delivery fails.
    ///
    /// A deferred batch is kept and sent again unchanged, under the same
    /// retry identity, at the next interval; the final drain gives it
    /// [`FINAL_ATTEMPTS`]. Any other refusal stops delivery and is recorded
    /// for the next logging call and `end`.
    async fn deliver(self: Arc<Self>, client: Arc<WyrdClient>, path: String, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut attempts = 0;
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                () = self.wake.notified() => {}
            }
            let closing = self.lock().closing;
            loop {
                let mut sending = self.sending.lock().await;
                if sending.is_none() {
                    *sending = self.lock().take_batch();
                }
                let Some(batch) = sending.as_ref() else {
                    break;
                };
                let sent: Result<RecordRunResponse, WyrdError> = client
                    .http
                    .request_json(Method::POST, &path, Some(batch))
                    .await;
                match sent {
                    Ok(_) => {
                        *sending = None;
                        self.lock().in_flight = 0;
                        attempts = 0;
                    }
                    Err(error)
                        if retryable(&error) && (!closing || attempts + 1 < FINAL_ATTEMPTS) =>
                    {
                        tracing::debug!(code = error.code(), "experiment batch deferred");
                        attempts += 1;
                        drop(sending);
                        if !closing {
                            break;
                        }
                        ticker.tick().await;
                    }
                    Err(error) => {
                        self.lock().failed = Some(error);
                        return;
                    }
                }
            }
            if closing {
                return;
            }
        }
    }
}

/// Room for one or more records, held while a Card publishes. Dropping it
/// unused, as a failed or abandoned publication does, releases the room.
struct Reservation {
    /// The writer the room is held in, until the records are queued.
    writer: Option<Arc<Writer>>,
    /// Number of reserved slots.
    count: usize,
}

impl Reservation {
    /// Queue `card` in the held room. A delivery that failed while the Card
    /// published reports that failure on the next call and on `end`.
    fn queue_card(mut self, card: CardRef) {
        if let Some(writer) = self.writer.take() {
            let mut queue = writer.lock();
            queue.reserved -= self.count;
            queue.cards.push(card);
        }
    }

    /// Queue one `artifact` reference in the held room.
    fn queue_artifact(mut self, artifact: RecordArtifact) {
        if let Some(writer) = self.writer.take() {
            let mut queue = writer.lock();
            queue.reserved -= self.count;
            queue.artifacts.push(artifact);
        }
    }

    /// Queue `artifacts` in the held room.
    fn queue_artifacts(mut self, artifacts: Vec<RecordArtifact>) {
        if let Some(writer) = self.writer.take() {
            let mut queue = writer.lock();
            queue.reserved -= self.count;
            queue.artifacts.extend(artifacts);
        }
    }
}

impl Drop for Reservation {
    /// Release the room when no records were queued in it.
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            writer.lock().reserved -= self.count;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;

    use secrecy::SecretString;
    use serde_json::{Value, json};
    use sha2::{Digest as _, Sha256};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_spec::experiment::{
        HardwareRecording, MAX_TEXT_CHARS, Metric, Parameter, RunStatus, RunSummary,
    };
    use wyrd_spec::reference::CardRef;

    use super::{ExperimentRun, FINAL_ATTEMPTS, ResumeRun, ResumeState, UploadedArtifact};

    /// The tenant-scoped path the test client sends `super::RUNS` requests to.
    const RUNS: &str = "/v1/tenants/acme/experiments/runs";
    /// Run id every test records into.
    const RUN: &str = "01a1fbca-1a7f-7903-b019-f43880cc4523";
    /// A delivery interval long enough that only `end` delivers.
    const NEVER: Duration = Duration::from_secs(3600);
    /// A delivery interval short enough that a logged record is sent at once.
    const SOON: Duration = Duration::from_millis(5);

    /// The summary the server would return for the running Run.
    ///
    /// # Panics
    /// Panics when the fixture is not a Run summary.
    fn summary(status: &str) -> RunSummary {
        serde_json::from_value(json!({
            "run_id": RUN,
            "experiment_ref": { "kind": "Experiment", "name": "churn", "version": "1.0.0" },
            "status": status,
            "started_at": "2026-01-01T00:00:00Z",
        }))
        .expect("the fixture is a Run summary")
    }

    /// A recording handle for the Run against `server`.
    ///
    /// # Panics
    /// Panics when the static configuration cannot build a client.
    fn recording(server: &MockServer, interval: Duration, capacity: usize) -> ExperimentRun {
        ExperimentRun::open(
            Arc::new(client(server)),
            &summary("running"),
            interval,
            capacity,
            ResumeState::default(),
            None,
        )
    }

    /// A client of `server`.
    ///
    /// # Panics
    /// Panics when the static configuration cannot build a client.
    fn client(server: &MockServer) -> crate::WyrdClient {
        crate::WyrdClient::with_config(crate::config::ClientConfig {
            credential: Some(SecretString::from("test-api-key")),
            tenant: Some("acme".to_owned()),
            http: crate::transport::HttpConfig {
                base_url: server.uri(),
                ..crate::transport::HttpConfig::default()
            },
            ..crate::config::ClientConfig::default()
        })
        .expect("static config builds a client")
    }

    /// One metric sample at `step`.
    ///
    /// # Panics
    /// Panics when the sample is invalid.
    fn loss(step: i64) -> Metric {
        Metric::new("loss", 0.5)
            .and_then(|metric| metric.with_step(step))
            .expect("the sample is valid")
    }

    /// Answer every record batch of the Run with `response`.
    async fn records(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path(format!("{RUNS}/{RUN}/records")))
            .respond_with(response)
            .mount(server)
            .await;
    }

    /// A stable problem answer with `status` and `code`.
    fn problem(status: u16, code: &str) -> ResponseTemplate {
        ResponseTemplate::new(status).set_body_json(json!({
            "type": "about:blank",
            "title": "refused",
            "status": status,
            "code": code,
            "detail": "refused by the test server",
        }))
    }

    /// Bodies of the requests `server` received at a path ending in `suffix`.
    ///
    /// # Panics
    /// Panics when a received body is not JSON.
    async fn received(server: &MockServer, suffix: &str) -> Vec<Value> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|request| request.url.path().ends_with(suffix))
            .map(|request| request.body_json().expect("the body is JSON"))
            .collect()
    }

    /// A handle on `run`'s delivery task that outlives the Run handle.
    ///
    /// # Panics
    /// Panics when the handle has no delivery task.
    fn delivery(run: &ExperimentRun) -> tokio::task::AbortHandle {
        run.delivery
            .as_ref()
            .map(tokio::task::JoinHandle::abort_handle)
            .expect("a handle has a delivery task")
    }

    /// Wait until the delivery task behind `delivery` has stopped.
    ///
    /// # Panics
    /// Panics when it is still running after thirty seconds.
    async fn finished(delivery: &tokio::task::AbortHandle) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !delivery.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the delivery task stops");
    }

    /// Wait until `run`'s delivery task has stopped on a refusal.
    async fn stopped(run: &ExperimentRun) {
        finished(&delivery(run)).await;
    }

    /// Answer the Run's end with the finished Run.
    async fn ends(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path(format!("{RUNS}/{RUN}/end")))
            .respond_with(ResponseTemplate::new(200).set_body_json(summary("finished")))
            .mount(server)
            .await;
    }

    /// An empty or oversized description is refused by the call that sets
    /// it and never queued; a valid one and a cleared one are delivered.
    #[tokio::test]
    async fn invalid_description_is_refused_before_it_is_queued() {
        let server = MockServer::start().await;
        records(
            &server,
            ResponseTemplate::new(200).set_body_json(json!({ "run_id": RUN, "sequence": 1 })),
        )
        .await;
        ends(&server).await;
        let run = recording(&server, NEVER, 16);
        run.set_description(Some("first pass".to_owned()))
            .expect("a description queues");

        for invalid in [String::new(), "x".repeat(MAX_TEXT_CHARS + 1)] {
            let refused = run
                .set_description(Some(invalid))
                .expect_err("the description is refused when set");
            assert_eq!(refused.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
        }

        run.end(RunStatus::Finished).await.expect("the Run ends");
        let batches = received(&server, "/records").await;
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0]["description"], "first pass");

        let run = recording(&server, NEVER, 16);
        run.set_description(None).expect("clearing queues");
        run.set_description(Some("x".repeat(MAX_TEXT_CHARS)))
            .expect("the longest description queues");
    }

    /// A full queue refuses a whole call and queues none of it, and what it
    /// already held is still delivered by `end`.
    #[tokio::test]
    async fn full_queue_refuses_the_call_and_keeps_what_it_held() {
        let server = MockServer::start().await;
        records(
            &server,
            ResponseTemplate::new(200).set_body_json(json!({ "run_id": RUN, "sequence": 1 })),
        )
        .await;
        Mock::given(method("POST"))
            .and(path(format!("{RUNS}/{RUN}/end")))
            .respond_with(ResponseTemplate::new(200).set_body_json(summary("finished")))
            .mount(&server)
            .await;
        let run = recording(&server, NEVER, 3);

        run.log_metrics(&[loss(1), loss(2)])
            .expect("two records fit");
        let refused = run
            .log_metrics(&[loss(3), loss(4)])
            .expect_err("two more records exceed the bound");
        assert_eq!(refused.code(), "WYRD_CLIENT_429_QUEUE_FULL");
        run.log_parameter(Parameter::new("depth", 8_i64).expect("valid"))
            .expect("one record still fits");
        let full = run
            .set_label("team", "growth")
            .expect_err("the queue is full");
        assert_eq!(full.code(), "WYRD_CLIENT_429_QUEUE_FULL");

        run.end(RunStatus::Finished).await.expect("the Run ends");
        let batches = received(&server, "/records").await;
        let steps: Vec<i64> = batches
            .iter()
            .flat_map(|batch| batch["metrics"].as_array().cloned().unwrap_or_default())
            .filter_map(|metric| metric["step"].as_i64())
            .collect();
        assert_eq!(steps, [1, 2], "only the accepted samples were delivered");
        assert_eq!(received(&server, "/end").await.len(), 1);
    }

    /// A batch the server refuses stops delivery: the next logging call and
    /// `end` both return the refusal, and the Run is not ended.
    #[tokio::test]
    async fn refused_delivery_fails_the_next_call_and_the_end() {
        let server = MockServer::start().await;
        records(
            &server,
            problem(409, "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"),
        )
        .await;
        let run = recording(&server, SOON, 100);

        run.log_parameter(Parameter::new("depth", 8_i64).expect("valid"))
            .expect("the queue accepts the parameter before any delivery");
        stopped(&run).await;
        let surfaced = run
            .log_metric(loss(1))
            .expect_err("the next logging call returns the refusal");
        assert_eq!(surfaced.code(), "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT");

        let ended = run
            .end(RunStatus::Finished)
            .await
            .expect_err("a Run with undelivered records does not end");
        assert_eq!(ended.code(), "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT");
        assert!(received(&server, "/end").await.is_empty());
    }

    /// The final drain sends a deferred batch again unchanged, under the same
    /// retry identity, a bounded number of times, then fails `end` without
    /// ending the Run.
    #[tokio::test]
    async fn final_drain_failure_is_reported_and_the_run_stays_open() {
        let server = MockServer::start().await;
        records(
            &server,
            problem(503, "WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE"),
        )
        .await;
        let run = recording(&server, SOON, 100);
        run.log_metric(loss(1)).expect("the sample queues");

        let ended = run
            .end(RunStatus::Finished)
            .await
            .expect_err("the drain fails");
        assert!(
            super::retryable(&ended),
            "the deferral the server kept answering is what end returns: {ended:?}"
        );
        let batches = received(&server, "/records").await;
        let attempts = usize::try_from(FINAL_ATTEMPTS).expect("fits");
        assert!(batches.len() >= attempts, "{} attempts", batches.len());
        let last = &batches[batches.len() - attempts..];
        assert!(
            last.iter().all(|batch| batch == &last[0]),
            "a deferred batch is resent unchanged, key included"
        );
        assert!(received(&server, "/end").await.is_empty());
    }

    /// A batch the server defers once is delivered again under the same
    /// retry identity, and the Run then ends.
    #[tokio::test]
    async fn deferred_batch_is_resent_under_the_same_identity() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("{RUNS}/{RUN}/records")))
            .respond_with(problem(503, "WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        records(
            &server,
            ResponseTemplate::new(200).set_body_json(json!({ "run_id": RUN, "sequence": 1 })),
        )
        .await;
        Mock::given(method("POST"))
            .and(path(format!("{RUNS}/{RUN}/end")))
            .respond_with(ResponseTemplate::new(200).set_body_json(summary("finished")))
            .mount(&server)
            .await;
        let run = recording(&server, SOON, 100);
        run.log_metric(loss(1)).expect("the sample queues");

        let ended = run.end(RunStatus::Finished).await.expect("the Run ends");
        assert_eq!(ended.status, RunStatus::Finished);
        let batches = received(&server, "/records").await;
        assert_eq!(batches.len(), 2, "one deferral, one acceptance");
        assert_eq!(batches[0], batches[1]);
        assert!(batches[0]["idempotency_key"].is_string());
    }

    /// An invalid record is refused before it is queued, so nothing of it is
    /// ever sent.
    #[tokio::test]
    async fn invalid_record_is_never_queued() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("{RUNS}/{RUN}/end")))
            .respond_with(ResponseTemplate::new(200).set_body_json(summary("finished")))
            .mount(&server)
            .await;
        let run = recording(&server, NEVER, 100);

        let reserved = run
            .set_label("wyrd.io/owner", "me")
            .expect_err("a reserved label key is refused");
        assert_eq!(reserved.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
        // A decoded record skips its constructor's checks; the call applies
        // them before it queues anything.
        let step: Metric =
            serde_json::from_value(json!({"name": "loss", "value": 0.5, "step": -1}))
                .expect("the shape decodes");
        let unnamed: Parameter =
            serde_json::from_value(json!({"name": "", "value": {"type": "int", "value": 1}}))
                .expect("the shape decodes");
        let weights: wyrd_spec::reference::CardRef = serde_json::from_value(json!({
            "kind": "Artifact", "name": "weights", "version": "1.0.0",
        }))
        .expect("the shape decodes");
        for refused in [
            run.log_metric(step),
            run.log_parameter(unnamed),
            run.log_artifact(weights.clone(), Some("../weights"))
                .await
                .map(drop),
            run.log_data(weights).await.map(drop),
        ] {
            let refused = refused.expect_err("an invalid record is refused");
            assert_eq!(refused.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
        }
        run.end(RunStatus::Finished).await.expect("the Run ends");
        assert!(received(&server, "/records").await.is_empty());
    }

    /// Dropping the handle returns without waiting for a delivery in flight
    /// and never ends the Run.
    #[tokio::test]
    async fn drop_neither_waits_nor_ends_the_run() {
        let server = MockServer::start().await;
        records(
            &server,
            ResponseTemplate::new(200)
                .set_body_json(json!({ "run_id": RUN, "sequence": 1 }))
                .set_delay(Duration::from_secs(600)),
        )
        .await;
        let run = recording(&server, SOON, 100);
        run.log_metric(loss(1)).expect("the sample queues");
        let delivery = delivery(&run);

        tokio::time::timeout(Duration::from_secs(30), async {
            while received(&server, "/records").await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the batch is in flight");
        drop(run);

        finished(&delivery).await;
        assert!(received(&server, "/end").await.is_empty());
    }

    /// A handle that samples hardware, against `server`.
    ///
    /// # Panics
    /// Panics when the static configuration cannot build a client.
    fn sampled(server: &MockServer) -> ExperimentRun {
        ExperimentRun::open(
            Arc::new(client(server)),
            &summary("running"),
            NEVER,
            1_000,
            ResumeState::default(),
            Some(HardwareRecording::default()),
        )
    }

    /// Ending a sampling handle takes a final sample, delivers it with the
    /// enabled hardware state before the end, and leaves no sampler running.
    #[tokio::test]
    async fn end_takes_a_final_hardware_sample_before_the_drain() {
        let server = MockServer::start().await;
        records(
            &server,
            ResponseTemplate::new(200).set_body_json(json!({ "run_id": RUN, "sequence": 1 })),
        )
        .await;
        ends(&server).await;
        let run = sampled(&server);
        let sampler = run
            .sampler
            .as_ref()
            .expect("the handle samples hardware")
            .0
            .abort_handle();

        run.end(RunStatus::Finished).await.expect("the Run ends");

        assert!(sampler.is_finished());
        let batches = received(&server, "/records").await;
        assert!(
            batches
                .iter()
                .any(|batch| batch["hardware"]["enabled"] == json!(true))
        );
        let names: Vec<&str> = batches
            .iter()
            .flat_map(|batch| {
                batch["hardware_measurements"]
                    .as_array()
                    .into_iter()
                    .flatten()
            })
            .filter_map(|sample| sample["name"].as_str())
            .collect();
        assert!(names.contains(&"memory.total_memory"), "{names:?}");
        assert!(names.contains(&"process.resident_memory"), "{names:?}");
        assert_eq!(received(&server, "/end").await.len(), 1);
    }

    /// Dropping a sampling handle stops its sampler without waiting.
    #[tokio::test]
    async fn drop_leaves_no_sampler_running() {
        let server = MockServer::start().await;
        let run = sampled(&server);
        let sampler = run
            .sampler
            .as_ref()
            .expect("the handle samples hardware")
            .0
            .abort_handle();

        drop(run);

        finished(&sampler).await;
    }

    /// A handle without hardware recording starts no sampler and sends no
    /// hardware state.
    #[tokio::test]
    async fn a_handle_without_hardware_recording_samples_nothing() {
        let server = MockServer::start().await;
        records(
            &server,
            ResponseTemplate::new(200).set_body_json(json!({ "run_id": RUN, "sequence": 1 })),
        )
        .await;
        ends(&server).await;
        let run = recording(&server, NEVER, 16);
        assert!(run.sampler.is_none());
        run.log_metric(loss(1)).expect("the sample queues");

        run.end(RunStatus::Finished).await.expect("the Run ends");

        for batch in received(&server, "/records").await {
            assert!(batch.get("hardware").is_none_or(Value::is_null), "{batch}");
            assert!(
                batch
                    .get("hardware_measurements")
                    .is_none_or(|samples| samples.as_array().is_none_or(Vec::is_empty)),
                "{batch}"
            );
        }
    }

    /// REQ-004: First parameter log enqueues, identical typed repeat is a
    /// no-op without enqueueing, and a changed value (including type mismatch
    /// like Int vs Float vs Str) fails locally with
    /// `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` before enqueueing.
    #[tokio::test]
    async fn parameter_cache_deduplicates_repeats_and_rejects_changes_locally() {
        let server = MockServer::start().await;
        records(
            &server,
            ResponseTemplate::new(200).set_body_json(json!({ "run_id": RUN, "sequence": 1 })),
        )
        .await;
        ends(&server).await;
        let run = recording(&server, NEVER, 16);

        run.log_parameter(Parameter::new("lr", 0.01_f64).expect("valid"))
            .expect("first log queues");
        run.log_parameter(Parameter::new("depth", 8_i64).expect("valid"))
            .expect("first int queues");
        // Identical typed repeats must not enqueue again.
        run.log_parameter(Parameter::new("lr", 0.01_f64).expect("valid"))
            .expect("identical float repeat succeeds");
        run.log_parameter(Parameter::new("depth", 8_i64).expect("valid"))
            .expect("identical int repeat succeeds");
        assert_eq!(run.writer.lock().parameters.len(), 2);

        // Changed value or changed type fails locally before enqueueing.
        for conflicting in [
            Parameter::new("lr", 0.02_f64).expect("valid"),
            Parameter::new("depth", 16_i64).expect("valid"),
            Parameter::new("depth", 8.0_f64).expect("valid"),
            Parameter::new("depth", "8").expect("valid"),
        ] {
            let err = run
                .log_parameter(conflicting)
                .expect_err("changed parameter conflicts locally");
            assert_eq!(err.code(), "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT");
        }
        assert_eq!(run.writer.lock().parameters.len(), 2);

        run.end(RunStatus::Finished).await.expect("the Run ends");
        let batches = received(&server, "/records").await;
        assert_eq!(batches.len(), 1);
        let sent = batches[0]["parameters"].as_array().expect("parameters");
        assert_eq!(sent.len(), 2);
    }

    /// REQ-004: A plural `log_parameters` call with a conflict (against cached
    /// values or within the same call) or queue refusal leaves BOTH the cache
    /// and the queue completely unchanged.
    #[tokio::test]
    async fn plural_parameter_conflict_or_queue_full_leaves_cache_and_queue_unchanged() {
        let server = MockServer::start().await;
        records(
            &server,
            ResponseTemplate::new(200).set_body_json(json!({ "run_id": RUN, "sequence": 1 })),
        )
        .await;
        ends(&server).await;
        let run = recording(&server, NEVER, 2);

        run.log_parameter(Parameter::new("a", 1_i64).expect("valid"))
            .expect("first queues");

        // Conflict against remembered value: new parameter "b" must NOT enter
        // the cache or queue.
        let conflict_cached = run
            .log_parameters(&[
                Parameter::new("b", 2_i64).expect("valid"),
                Parameter::new("a", 99_i64).expect("valid"),
            ])
            .expect_err("conflict against cached fails whole call");
        assert_eq!(
            conflict_cached.code(),
            "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
        );
        assert!(!run.writer.lock().parameters_seen.contains_key("b"));
        assert_eq!(run.writer.lock().parameters.len(), 1);

        // Conflict within the same plural call: "b" must NOT enter cache/queue.
        let conflict_in_call = run
            .log_parameters(&[
                Parameter::new("b", 2_i64).expect("valid"),
                Parameter::new("b", 3_i64).expect("valid"),
            ])
            .expect_err("within-call conflict fails whole call");
        assert_eq!(
            conflict_in_call.code(),
            "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
        );
        assert!(!run.writer.lock().parameters_seen.contains_key("b"));
        assert_eq!(run.writer.lock().parameters.len(), 1);

        // Queue full (capacity 2, 1 already queued, trying to add 2 new):
        // neither "b" nor "c" may enter the cache or queue.
        let full = run
            .log_parameters(&[
                Parameter::new("b", 2_i64).expect("valid"),
                Parameter::new("c", 3_i64).expect("valid"),
            ])
            .expect_err("exceeds queue capacity");
        assert_eq!(full.code(), "WYRD_CLIENT_429_QUEUE_FULL");
        assert!(!run.writer.lock().parameters_seen.contains_key("b"));
        assert!(!run.writer.lock().parameters_seen.contains_key("c"));
        assert_eq!(run.writer.lock().parameters.len(), 1);

        // Because "b" was not remembered on refusal, logging "b" with a
        // different value (1 slot left) succeeds.
        run.log_parameters(&[
            Parameter::new("a", 1_i64).expect("valid"),
            Parameter::new("b", 42_i64).expect("valid"),
            Parameter::new("b", 42_i64).expect("valid"),
        ])
        .expect("identical repeats take 0 slots; one new parameter fits");
        assert_eq!(run.writer.lock().parameters.len(), 2);

        run.end(RunStatus::Finished).await.expect("the Run ends");
        let batches = received(&server, "/records").await;
        assert_eq!(batches.len(), 1);
        let sent = batches[0]["parameters"].as_array().expect("parameters");
        assert_eq!(sent.len(), 2);
    }

    /// REQ-004: A failed writer surfaces its error even when repeating an
    /// already-cached parameter.
    #[tokio::test]
    async fn failed_writer_surfaces_error_even_for_cached_parameter_repeat() {
        let server = MockServer::start().await;
        records(&server, problem(409, "WYRD_EXPERIMENT_409_RUN_CLOSED")).await;
        let run = recording(&server, SOON, 16);

        run.log_parameter(Parameter::new("depth", 8_i64).expect("valid"))
            .expect("initial parameter queues");
        stopped(&run).await;

        let err = run
            .log_parameter(Parameter::new("depth", 8_i64).expect("valid"))
            .expect_err("failed writer surfaces error before cache hit");
        assert_eq!(err.code(), "WYRD_EXPERIMENT_409_RUN_CLOSED");
    }

    /// REQ-004 & REQ-006: `resume_run` seeds both the parameter cache and the
    /// uploaded-file cache from existing Run reads (`get_run`,
    /// `list_artifacts`, `list_files`), and fails explicitly when readback
    /// fails.
    #[tokio::test]
    async fn resume_run_seeds_parameter_and_upload_caches_from_readback() {
        let server = MockServer::start().await;
        let run_id = wyrd_spec::vala::ids::RunId::from_string(RUN.to_owned());
        let text = "hello resumed world";
        let digest = hex::encode(Sha256::digest(text.as_bytes()));
        let artifact_card: CardRef = serde_json::from_value(json!({
            "kind": "Artifact",
            "name": "run-abc-notes-summary-txt",
            "version": "1.0.0",
            "uid": "01950000-0000-7000-8000-000000000001",
        }))
        .expect("valid card ref");
        let storage_path = "01950000-0000-7000-8000-0000000000aa/cards/01950000-0000-7000-8000-000000000001/summary.txt";

        Mock::given(method("POST"))
            .and(path(format!("{RUNS}/{RUN}/resume")))
            .respond_with(ResponseTemplate::new(200).set_body_json(summary("running")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{RUNS}/{RUN}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "run_id": RUN,
                "experiment_ref": { "kind": "Experiment", "name": "churn", "version": "1.0.0" },
                "status": "running",
                "started_at": "2026-01-01T00:00:00Z",
                "parameters": {
                    "depth": { "type": "int", "value": 8 }
                },
                "cards": [],
                "hardware": { "enabled": false }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{RUNS}/{RUN}/artifacts")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "items": [{
                    "kind": "file",
                    "path": "notes/summary.txt",
                    "storage_path": storage_path,
                    "recorded_at": "2026-01-01T00:00:01Z",
                    "current": true
                }]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{RUNS}/{RUN}/files")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "items": [{
                    "path": "notes/summary.txt",
                    "output_path": "notes/summary.txt",
                    "artifact": artifact_card,
                    "relative_path": "summary.txt",
                    "size_bytes": text.len(),
                    "sha256": digest,
                    "recorded_at": "2026-01-01T00:00:01Z"
                }]
            })))
            .mount(&server)
            .await;
        ends(&server).await;

        let experiments = client(&server).experiments();
        let run = experiments
            .resume_run(&run_id, ResumeRun::default())
            .await
            .expect("resume succeeds");

        // Identical parameter repeat is a no-op; changed value conflicts locally.
        run.log_parameter(Parameter::new("depth", 8_i64).expect("valid"))
            .expect("seeded repeat is a no-op");
        let conflict = run
            .log_parameter(Parameter::new("depth", 16_i64).expect("valid"))
            .expect_err("seeded change conflicts locally");
        assert_eq!(conflict.code(), "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT");

        // Unchanged upload hits the restored upload cache without calling
        // declaration/upload endpoints or enqueueing a record.
        let reused = run
            .log_text(text, "notes/summary.txt")
            .await
            .expect("unchanged upload reuses restored reference");
        assert_eq!(reused, artifact_card);

        run.end(RunStatus::Finished).await.expect("the Run ends");
        assert!(
            received(&server, "/records").await.is_empty(),
            "neither repeated parameter nor unchanged upload was enqueued"
        );
    }

    /// REQ-004: `resume_run` surfaces readback failures explicitly rather than
    /// silently seeding an empty cache.
    #[tokio::test]
    async fn resume_run_surfaces_readback_failure_explicitly() {
        let server = MockServer::start().await;
        let run_id = wyrd_spec::vala::ids::RunId::from_string(RUN.to_owned());
        Mock::given(method("POST"))
            .and(path(format!("{RUNS}/{RUN}/resume")))
            .respond_with(ResponseTemplate::new(200).set_body_json(summary("running")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{RUNS}/{RUN}")))
            .respond_with(problem(503, "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"))
            .mount(&server)
            .await;

        let experiments = client(&server).experiments();
        let err = experiments
            .resume_run(&run_id, ResumeRun::default())
            .await
            .expect_err("failed get_run is returned explicitly");
        assert_eq!(err.code(), "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE");
    }

    /// REQ-006: Repeating an unchanged upload on the same handle returns the
    /// remembered reference without uploading or enqueueing, while changed
    /// content attempts a new publication.
    #[tokio::test]
    async fn upload_cache_reuses_unchanged_and_republishes_changed_content() {
        let server = MockServer::start().await;
        ends(&server).await;
        let initial = "snapshot v1";
        let card_v1: CardRef = serde_json::from_value(json!({
            "kind": "Artifact",
            "name": "run-abc-notes-v1",
            "version": "1.0.0",
            "uid": "01950000-0000-7000-8000-000000000002",
        }))
        .expect("valid card ref");
        let mut uploaded = HashMap::new();
        uploaded.insert(
            "notes/v1.txt".to_owned(),
            UploadedArtifact {
                sha256: hex::encode(Sha256::digest(initial.as_bytes())),
                card: card_v1.clone(),
                storage_path:
                    "01950000-0000-7000-8000-0000000000aa/cards/01950000-0000-7000-8000-000000000002/v1.txt"
                        .to_owned(),
            },
        );
        let run = ExperimentRun::open(
            Arc::new(client(&server)),
            &summary("running"),
            NEVER,
            16,
            ResumeState {
                uploaded,
                ..ResumeState::default()
            },
            None,
        );

        // Unchanged text returns remembered CardRef with zero HTTP calls.
        let reused = run
            .log_text(initial, "notes/v1.txt")
            .await
            .expect("unchanged text hits cache");
        assert_eq!(reused, card_v1);
        assert!(
            server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty()
        );

        // Changed text misses the cache and attempts declaration against the
        // server (which is unmounted here, proving it attempted upload).
        let changed = run.log_text("snapshot v2", "notes/v1.txt").await;
        assert!(
            changed.is_err(),
            "changed content bypasses cache and attempts publication"
        );
        assert!(
            !server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "changed content contacted the server for a new snapshot"
        );

        run.end(RunStatus::Finished).await.expect("the Run ends");
        assert!(received(&server, "/records").await.is_empty());
    }
}
