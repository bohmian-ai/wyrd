//! Experiment tracking: start or resume a Run, record into it, and read Runs.
//!
//! [`Experiments`] is the tenant-scoped handle. Starting or resuming returns an
//! [`ExperimentRun`] whose logging calls validate and enqueue synchronously;
//! a background task delivers the queue to the server in periodic batches,
//! and [`ExperimentRun::end`] is the one awaited completion. A successful
//! logging call means the bounded local queue accepted the record, not that
//! the server holds it: delivery failures surface on a later logging call and
//! on `end`, and a full queue refuses the record instead of dropping it.

use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::Utc;
use reqwest::Method;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use uuid::Uuid;
pub use wyrd_spec::card::common::ParameterValue;
use wyrd_spec::error::WyrdError;
pub use wyrd_spec::experiment::{
    CardAssociation, CardFilter, CardRole, Comparison, ExperimentSelector, ExperimentSource,
    HardwareLimitation, HardwareRecording, Metric, MetricHistoryQuery, MetricPoint,
    MetricPredicate, Page, Parameter, Recording, RunArtifact, RunArtifactsQuery,
    RunCardAssociation, RunQuery, RunRecord, RunSort, RunStatus, RunSummary, SortDirection,
    SourceFilter,
};
use wyrd_spec::experiment::{
    DescriptionChange, EndRunRequest, MAX_BATCH_ITEMS, MAX_BATCH_METRICS, RecordRunRequest,
    RecordRunResponse, StartRunRequest,
};
use wyrd_spec::ids::CardName;
use wyrd_spec::metadata::{LabelKey, LabelValue, Labels};
use wyrd_spec::reference::CardRef;
pub use wyrd_spec::vala::ids::RunId;

use crate::client::WyrdClient;

/// Collection path of the tracking Run resource.
const RUNS: &str = "/v1/experiments/runs";
/// How often a Run's queued records are delivered.
const DELIVERY_INTERVAL: Duration = Duration::from_secs(1);
/// Most records a Run holds locally before logging is refused.
const QUEUE_CAPACITY: usize = 10_000;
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
        let summary = self.post(RUNS, &start.request).await?;
        Ok(self.recording(&summary))
    }

    /// Resume one unfinished Run and return a new recording handle for it.
    ///
    /// Records an earlier handle accepted locally but never delivered are
    /// not recovered.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown or
    /// unreadable Run and `WYRD_EXPERIMENT_409_RUN_CLOSED` for a terminal one.
    pub async fn resume_run(&self, run_id: &RunId) -> Result<ExperimentRun, WyrdError> {
        let summary: RunSummary = self
            .client
            .http
            .request_json(Method::POST, &run_path(run_id, "/resume"), None::<&()>)
            .await?;
        Ok(self.recording(&summary))
    }

    /// Read one Run in full.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_404_RUN_NOT_FOUND` for an unknown or
    /// unreadable Run.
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

    /// The recording handle of the Run `summary` describes.
    fn recording(&self, summary: &RunSummary) -> ExperimentRun {
        ExperimentRun::open(
            Arc::clone(&self.client),
            summary,
            DELIVERY_INTERVAL,
            QUEUE_CAPACITY,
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
        Ok(StartRun { request })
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
    /// Client the final end is sent through.
    client: Arc<WyrdClient>,
    /// Queue shared with the delivery task.
    writer: Arc<Writer>,
    /// The delivery task, taken by `end`.
    delivery: Option<JoinHandle<()>>,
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
    /// Stop periodic delivery without waiting for it.
    fn drop(&mut self) {
        if let Some(delivery) = &self.delivery {
            delivery.abort();
        }
    }
}

impl ExperimentRun {
    /// Open the handle of the Run `summary` describes and spawn its
    /// delivery task on the current Tokio runtime.
    fn open(
        client: Arc<WyrdClient>,
        summary: &RunSummary,
        interval: Duration,
        capacity: usize,
    ) -> Self {
        let writer = Arc::new(Writer {
            queue: Mutex::new(Queue::default()),
            wake: Notify::new(),
            capacity,
        });
        let delivery = tokio::spawn(Arc::clone(&writer).deliver(
            Arc::clone(&client),
            run_path(&summary.run_id, "/records"),
            interval,
        ));
        Self {
            run_id: summary.run_id.clone(),
            experiment_ref: summary.experiment_ref.clone(),
            client,
            writer,
            delivery: Some(delivery),
        }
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

    /// Queue one metric sample, stamping the current time when it carries
    /// no observation timestamp.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid sample,
    /// `WYRD_CLIENT_429_QUEUE_FULL` when the queue is full, or the error that
    /// stopped an earlier delivery.
    pub fn log_metric(&self, metric: Metric) -> Result<(), WyrdError> {
        self.log_metrics([metric])
    }

    /// Queue metric samples in order; all are queued or none.
    ///
    /// # Errors
    /// As [`Self::log_metric`].
    pub fn log_metrics(&self, metrics: impl IntoIterator<Item = Metric>) -> Result<(), WyrdError> {
        let now = Utc::now();
        let metrics = metrics
            .into_iter()
            .map(|metric| {
                metric.validate()?;
                Ok(match metric.timestamp() {
                    Some(_) => metric,
                    None => metric.with_timestamp(now),
                })
            })
            .collect::<Result<Vec<_>, WyrdError>>()?;
        self.writer
            .enqueue(metrics.len(), |queue| queue.metrics.extend(metrics))
    }

    /// Queue one parameter. Its first value is fixed for the Run.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid parameter,
    /// `WYRD_CLIENT_429_QUEUE_FULL` when the queue is full, or the error that
    /// stopped an earlier delivery.
    pub fn log_parameter(&self, parameter: Parameter) -> Result<(), WyrdError> {
        self.log_parameters([parameter])
    }

    /// Queue parameters; all are queued or none.
    ///
    /// # Errors
    /// As [`Self::log_parameter`].
    pub fn log_parameters(
        &self,
        parameters: impl IntoIterator<Item = Parameter>,
    ) -> Result<(), WyrdError> {
        let parameters = parameters
            .into_iter()
            .map(|parameter| parameter.validate().map(|()| parameter))
            .collect::<Result<Vec<_>, WyrdError>>()?;
        self.writer.enqueue(parameters.len(), |queue| {
            queue.parameters.extend(parameters);
        })
    }

    /// Queue the association of one exact Card with the Run.
    ///
    /// # Errors
    /// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for an invalid context or
    /// path, `WYRD_CLIENT_429_QUEUE_FULL` when the queue is full, or the
    /// error that stopped an earlier delivery.
    pub fn log_card(&self, association: CardAssociation) -> Result<(), WyrdError> {
        association.validate()?;
        self.writer
            .enqueue(1, |queue| queue.associations.push(association))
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
        })
    }

    /// Queue a new description; `None` clears it.
    ///
    /// # Errors
    /// Returns `WYRD_CLIENT_429_QUEUE_FULL` when the queue is full, or the
    /// error that stopped an earlier delivery.
    pub fn set_description(&self, description: Option<String>) -> Result<(), WyrdError> {
        self.writer
            .enqueue(1, |queue| queue.description = description.into())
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
    /// Queued label changes.
    labels: Labels,
    /// Queued description change.
    description: DescriptionChange,
    /// Queued Card associations.
    associations: Vec<CardAssociation>,
    /// Records of the batch being delivered, which still count against the
    /// writer's capacity until the server accepts them.
    in_flight: usize,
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
            + self.associations.len()
            + self.labels.len()
            + usize::from(!self.description.is_keep())
    }

    /// Take the next batch within the server's batch bounds under a fresh
    /// retry identity, or `None` when nothing is queued.
    ///
    /// Metrics wait until every queued association has been taken, so a
    /// sample never precedes the association its context names.
    fn take_batch(&mut self) -> Option<RecordRunRequest> {
        let mut batch = RecordRunRequest::new(Uuid::now_v7());
        batch.associations = drain_front(&mut self.associations, MAX_BATCH_ITEMS);
        batch.parameters = drain_front(&mut self.parameters, MAX_BATCH_ITEMS);
        batch.description = std::mem::take(&mut self.description);
        while batch.labels.len() < MAX_BATCH_ITEMS
            && let Some((key, value)) = self.labels.pop_first()
        {
            batch.labels.insert(key, value);
        }
        if self.associations.is_empty() {
            batch.metrics = drain_front(&mut self.metrics, MAX_BATCH_METRICS);
        }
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
        + batch.associations.len()
        + batch.labels.len()
        + usize::from(!batch.description.is_keep())
}

/// Whether the server deferred a batch that may be sent again unchanged.
fn retryable(error: &WyrdError) -> bool {
    matches!(error.status(), 429 | 502..=504)
}

/// The bounded queue of one Run and the signal that starts its final drain.
struct Writer {
    /// Queued records and delivery state.
    queue: Mutex<Queue>,
    /// Wakes the delivery task for the final drain.
    wake: Notify,
    /// Most records queued or in flight.
    capacity: usize,
}

impl Writer {
    /// Lock the queue. A panic while it was held cannot leave it torn: every
    /// mutation is a single push, insert, or assignment.
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Add `records` records with `add` unless delivery failed or they would
    /// exceed the bound. A replaced label or description counts as new, so
    /// the bound is never exceeded.
    fn enqueue(&self, records: usize, add: impl FnOnce(&mut Queue)) -> Result<(), WyrdError> {
        let mut queue = self.lock();
        if let Some(error) = &queue.failed {
            return Err(error.clone());
        }
        let held = queue.waiting() + queue.in_flight;
        if held + records > self.capacity {
            return Err(WyrdError::ClientQueueFull {
                message: "the Run's local queue is full; no record of this call was queued"
                    .to_owned(),
                details: serde_json::json!({ "capacity": self.capacity, "queued": held }),
            });
        }
        add(&mut queue);
        drop(queue);
        Ok(())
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
        let mut deferred: Option<RecordRunRequest> = None;
        let mut attempts = 0;
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                () = self.wake.notified() => {}
            }
            let closing = self.lock().closing;
            loop {
                let Some(batch) = deferred.take().or_else(|| self.lock().take_batch()) else {
                    break;
                };
                let sent: Result<RecordRunResponse, WyrdError> = client
                    .http
                    .request_json(Method::POST, &path, Some(&batch))
                    .await;
                match sent {
                    Ok(_) => {
                        self.lock().in_flight = 0;
                        attempts = 0;
                    }
                    Err(error)
                        if retryable(&error) && (!closing || attempts + 1 < FINAL_ATTEMPTS) =>
                    {
                        tracing::debug!(code = error.code(), "experiment batch deferred");
                        attempts += 1;
                        deferred = Some(batch);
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
