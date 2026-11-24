//! Thin napi projection of the shared Experiment tracking client.
//!
//! Node passes records, options and queries as JSON text and table rows as an
//! Arrow IPC stream; both decode into the typed `wyrd-spec`
//! contracts here. Validation, the writer, delivery, hardware sampling,
//! publication and every read stay in [`wyrd_client::experiments`]. Results
//! project through [`NativeLifecycleResult`] and [`NativeWyrdError`], so
//! catalog error metadata reaches TypeScript unchanged.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use napi::Env;
use napi::bindgen_prelude::{Buffer, PromiseRaw};
use napi_derive::napi;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::RwLock;
use wyrd_client::experiments::{
    ArtifactSource, CardRole, ExperimentRun, ExperimentSelector, ExperimentSource, Experiments,
    Metric, MetricHistoryQuery, Parameter, ResumeRun, RunArtifactsQuery, RunId, RunQuery,
    RunStatus, StartRun, TableData,
};
use wyrd_spec::error::WyrdError;
use wyrd_spec::reference::CardRef;
use wyrd_spec::vala::api::PhysicalLayoutWire;

use crate::client::NativeWyrdClient;
use crate::{NativeLifecycleResult, NativeWyrdError};

/// Decode one JSON argument into its typed contract.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` naming `field` when the text
/// is not JSON matching the contract.
fn decode<T: DeserializeOwned>(field: &str, json: &str) -> Result<T, WyrdError> {
    serde_json::from_str(json)
        .map_err(|error| WyrdError::experiment_invalid_input(field, error.to_string()))
}

/// The refusal of a call on a handle that has ended, or is ending, its Run.
fn closed(run_id: &RunId) -> WyrdError {
    WyrdError::ExperimentRunClosed {
        message: "this handle has ended its Run and records nothing more".to_owned(),
        details: serde_json::json!({ "run_id": run_id.as_str() }),
    }
}

/// The batches of an Arrow IPC stream, in order, without copying their
/// rows: a chunked Table's non-empty batches, or one empty batch of its
/// schema when it has no rows, so a typed empty Table still binds its output.
///
/// # Errors
/// Returns a napi error when the bytes are not an Arrow IPC stream.
fn table_batches(ipc: &[u8]) -> napi::Result<Vec<arrow::record_batch::RecordBatch>> {
    let reason = |error: arrow::error::ArrowError| napi::Error::from_reason(error.to_string());
    let reader = arrow::ipc::reader::StreamReader::try_new(std::io::Cursor::new(ipc), None)
        .map_err(reason)?;
    let schema = reader.schema();
    let mut batches = Vec::new();
    for batch in reader {
        let batch = batch.map_err(reason)?;
        if batch.num_rows() > 0 {
            batches.push(batch);
        }
    }
    if batches.is_empty() {
        batches.push(arrow::record_batch::RecordBatch::new_empty(schema));
    }
    Ok(batches)
}

/// Portable table rows as Node passes them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TableRows {
    /// Column names, in order.
    columns: Vec<String>,
    /// Rows, each one cell per column.
    rows: Vec<Vec<serde_json::Value>>,
}

/// The step and observation instant a name-to-value metric mapping shares.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchOptions {
    /// Step of every sample; 0 when omitted.
    #[serde(default)]
    step: i64,
    /// Observation instant of every sample; captured when logged if omitted.
    timestamp: Option<DateTime<Utc>>,
}

/// Decode metric samples: a JSON array of records, or a name-to-value
/// mapping expanded with the shared batch options.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_422_INVALID_INPUT` for malformed records or
/// options, or for batch options given with records, which carry their own.
fn metrics(metrics_json: &str, options_json: Option<&str>) -> Result<Vec<Metric>, WyrdError> {
    let options = options_json
        .map(|options| decode::<BatchOptions>("metrics.options", options))
        .transpose()?;
    if metrics_json.trim_start().starts_with('[') {
        if options.is_some() {
            return Err(WyrdError::experiment_invalid_input(
                "metrics",
                "step and timestamp apply only to a name-to-value mapping; records carry their own",
            ));
        }
        return decode("metrics", metrics_json);
    }
    let options = options.unwrap_or(BatchOptions {
        step: 0,
        timestamp: None,
    });
    decode::<BTreeMap<String, f64>>("metrics", metrics_json)?
        .into_iter()
        .map(|(name, value)| {
            let metric = Metric::new(name, value)?.with_step(options.step)?;
            Ok(match options.timestamp {
                Some(timestamp) => metric.with_timestamp(timestamp),
                None => metric,
            })
        })
        .collect()
}

/// The optional start fields and Experiment selector `startRun` passes, in
/// their wire spelling.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartOptions {
    /// Name or exact reference of the Experiment.
    experiment: ExperimentSelector,
    /// Display name of the Run.
    run_name: Option<String>,
    /// Free-text description.
    description: Option<String>,
    /// Labels the Run starts with.
    #[serde(default)]
    labels: BTreeMap<String, String>,
    /// Parent Run this one nests under.
    parent_run_id: Option<RunId>,
    /// Where the producing code came from.
    source: Option<ExperimentSource>,
}

impl StartOptions {
    /// Build the validated start request.
    ///
    /// # Errors
    /// Returns the builder's `WYRD_EXPERIMENT_422_INVALID_INPUT`.
    fn start(self, record_hardware: bool) -> Result<StartRun, WyrdError> {
        let mut start = match self.experiment {
            ExperimentSelector::Name(name) => StartRun::builder(name.as_str()),
            ExperimentSelector::Exact(card) => StartRun::exact(card),
        };
        if let Some(run_name) = self.run_name {
            start = start.run_name(run_name);
        }
        if let Some(description) = self.description {
            start = start.description(description);
        }
        for (key, value) in self.labels {
            start = start.label(key, value);
        }
        if let Some(parent) = self.parent_run_id {
            start = start.parent(parent);
        }
        if let Some(source) = self.source {
            start = start.source(source);
        }
        start.record_hardware(record_hardware).build()
    }
}

/// Tenant-scoped Experiment tracking handle over the shared client.
#[napi]
pub struct NativeExperiments {
    /// Shared tracking handle owning transport and authentication.
    experiments: Experiments,
}

/// Closed result of starting or resuming one Run: its handle or a catalog
/// error.
#[napi(object, object_from_js = false)]
pub struct NativeExperimentRunResult {
    /// Recording handle when the Run started or resumed.
    pub handle: Option<NativeExperimentRun>,
    /// Catalog failure otherwise.
    pub error: Option<NativeWyrdError>,
}

impl NativeExperimentRunResult {
    /// Project an opened handle or the error that refused it.
    fn from(result: Result<ExperimentRun, WyrdError>) -> Self {
        match result {
            Ok(run) => Self {
                handle: Some(NativeExperimentRun::new(run)),
                error: None,
            },
            Err(error) => Self {
                handle: None,
                error: Some(NativeWyrdError::from_wyrd(&error)),
            },
        }
    }
}

#[napi]
impl NativeWyrdClient {
    /// The tracking handle of this client's principal; nothing is sent until
    /// the first tracking request.
    #[napi]
    pub fn experiments(&self) -> NativeExperiments {
        NativeExperiments {
            experiments: self.client.experiments(),
        }
    }
}

#[napi]
impl NativeExperiments {
    /// Start one fresh Run from its JSON start options.
    ///
    /// # Errors
    /// Never returns a napi error; failures are carried in the result.
    #[napi]
    pub fn start_run<'env>(
        &self,
        env: &'env Env,
        options_json: String,
        record_hardware: bool,
    ) -> napi::Result<PromiseRaw<'env, NativeExperimentRunResult>> {
        let experiments = self.experiments.clone();
        crate::trace::spawn(env, async move {
            let started = match decode::<StartOptions>("start", &options_json)
                .and_then(|options| options.start(record_hardware))
            {
                Ok(start) => experiments.start_run(start).await,
                Err(error) => Err(error),
            };
            Ok(NativeExperimentRunResult::from(started))
        })
    }

    /// Open a new recording handle for one unfinished Run.
    ///
    /// # Errors
    /// Never returns a napi error; failures are carried in the result.
    #[napi]
    pub fn resume_run<'env>(
        &self,
        env: &'env Env,
        run_id: String,
        record_hardware: bool,
    ) -> napi::Result<PromiseRaw<'env, NativeExperimentRunResult>> {
        let experiments = self.experiments.clone();
        let options = ResumeRun::default().record_hardware(record_hardware);
        crate::trace::spawn(env, async move {
            let resumed = experiments
                .resume_run(&RunId::from_string(run_id), options)
                .await;
            Ok(NativeExperimentRunResult::from(resumed))
        })
    }

    /// Read one Run in full.
    ///
    /// # Errors
    /// Returns a napi error only when the Run cannot be serialized.
    #[napi]
    pub fn get_run<'env>(
        &self,
        env: &'env Env,
        run_id: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let experiments = self.experiments.clone();
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(experiments.get_run(&RunId::from_string(run_id)).await)
        })
    }

    /// Search the Runs the caller may read with a JSON `RunQuery`.
    ///
    /// # Errors
    /// Returns a napi error only when the page cannot be serialized.
    #[napi]
    pub fn search_runs<'env>(
        &self,
        env: &'env Env,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let experiments = self.experiments.clone();
        crate::trace::spawn(env, async move {
            let page = match decode::<RunQuery>("query", &query_json) {
                Ok(query) => experiments.search_runs(&query).await,
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(page)
        })
    }

    /// Read one page of a metric's samples with a JSON `MetricHistoryQuery`.
    ///
    /// # Errors
    /// Returns a napi error only when the page cannot be serialized.
    #[napi]
    pub fn get_metric_history<'env>(
        &self,
        env: &'env Env,
        run_id: String,
        name: String,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let experiments = self.experiments.clone();
        crate::trace::spawn(env, async move {
            let page = match decode::<MetricHistoryQuery>("query", &query_json) {
                Ok(query) => {
                    experiments
                        .get_metric_history(&RunId::from_string(run_id), &name, &query)
                        .await
                }
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(page)
        })
    }

    /// Download and verify the Artifact a Run recorded at `path` into the
    /// directory `destination`: the current snapshot, or the exact Artifact
    /// `artifact_json` names.
    ///
    /// # Errors
    /// Returns a napi error only when the outcome cannot be serialized; the
    /// promise resolves the shared client's selection, read and download
    /// errors.
    #[napi]
    pub fn download_artifact<'env>(
        &self,
        env: &'env Env,
        run_id: String,
        path: String,
        destination: String,
        artifact_json: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let experiments = self.experiments.clone();
        crate::trace::spawn(env, async move {
            let outcome = match artifact_json
                .map(|artifact| decode::<CardRef>("artifact", &artifact))
                .transpose()
            {
                Ok(artifact) => {
                    experiments
                        .download_artifact(
                            &RunId::from_string(run_id),
                            &path,
                            destination,
                            artifact.as_ref(),
                        )
                        .await
                }
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(outcome)
        })
    }

    /// Read one page of a Run's Artifact outputs with a JSON
    /// `RunArtifactsQuery`.
    ///
    /// # Errors
    /// Returns a napi error only when the page cannot be serialized.
    #[napi]
    pub fn list_artifacts<'env>(
        &self,
        env: &'env Env,
        run_id: String,
        query_json: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let experiments = self.experiments.clone();
        crate::trace::spawn(env, async move {
            let page = match decode::<RunArtifactsQuery>("query", &query_json) {
                Ok(query) => {
                    experiments
                        .list_artifacts(&RunId::from_string(run_id), &query)
                        .await
                }
                Err(error) => Err(error),
            };
            NativeLifecycleResult::outcome(page)
        })
    }
}

/// The recording handle of one Run.
///
/// Recording methods validate and queue synchronously on the JavaScript
/// thread; publication, links and `end` resolve as promises. `end` takes the
/// shared client's handle, after which every recording call is refused with
/// `WYRD_EXPERIMENT_409_RUN_CLOSED`; a repeated end after a successful one
/// is the server's same-status replay. Collecting the handle without ending
/// it stops its delivery and sampler.
#[napi]
pub struct NativeExperimentRun {
    /// Identity of the Run.
    run_id: RunId,
    /// Exact Experiment the Run belongs to.
    experiment_ref: CardRef,
    /// Name the Run was started with.
    run_name: Option<String>,
    /// The shared client's handle; a read lock records or publishes, and
    /// `end` takes it.
    run: Arc<RwLock<Option<ExperimentRun>>>,
    /// Set once `end` succeeded: a repeated end is sent to the server, which
    /// replays the same status and refuses another, while a handle whose end
    /// failed stays closed.
    ended: Arc<std::sync::OnceLock<Experiments>>,
}

impl NativeExperimentRun {
    /// Wrap an opened shared-client handle.
    fn new(run: ExperimentRun) -> Self {
        Self {
            run_id: run.run_id().clone(),
            experiment_ref: run.experiment_ref().clone(),
            run_name: run.run_name().map(str::to_owned),
            run: Arc::new(RwLock::new(Some(run))),
            ended: Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Run one queueing call on the open handle; `None` when it queued.
    ///
    /// The handle is never waited for: while `end` holds it the Run is
    /// ending and the call is refused as closed.
    fn queue(
        &self,
        call: impl FnOnce(&ExperimentRun) -> Result<(), WyrdError>,
    ) -> Option<NativeWyrdError> {
        let result = match self.run.try_read() {
            Ok(run) => run.as_ref().map_or_else(|| Err(closed(&self.run_id)), call),
            Err(_) => Err(closed(&self.run_id)),
        };
        result.err().map(|error| NativeWyrdError::from_wyrd(&error))
    }

    /// Run one publication on the open handle as a promise of its JSON
    /// result.
    ///
    /// # Errors
    /// Returns a napi error only when the result cannot be serialized.
    fn publish<'env, T, F>(
        &self,
        env: &'env Env,
        call: impl FnOnce(Arc<RwLock<Option<ExperimentRun>>>) -> F + Send + 'static,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>>
    where
        T: serde::Serialize,
        F: Future<Output = Result<T, WyrdError>> + Send + 'static,
    {
        let run = Arc::clone(&self.run);
        crate::trace::spawn(env, async move {
            NativeLifecycleResult::outcome(call(run).await)
        })
    }
}

/// Await `call` on the open handle `run`, refused once it has ended.
///
/// # Errors
/// Returns `WYRD_EXPERIMENT_409_RUN_CLOSED` after `end`, otherwise the
/// error of `call`.
async fn on_open<T>(
    run: &RwLock<Option<ExperimentRun>>,
    run_id: &RunId,
    call: impl AsyncFnOnce(&ExperimentRun) -> Result<T, WyrdError>,
) -> Result<T, WyrdError> {
    let run = run.read().await;
    call(run.as_ref().ok_or_else(|| closed(run_id))?).await
}

#[napi]
impl NativeExperimentRun {
    /// Identity of the Run.
    #[napi(getter)]
    pub fn run_id(&self) -> String {
        self.run_id.as_str().to_owned()
    }

    /// Exact Experiment the Run belongs to, as JSON.
    ///
    /// # Errors
    /// Returns a napi error when the reference cannot be serialized.
    #[napi(getter)]
    pub fn experiment_ref_json(&self) -> napi::Result<String> {
        serde_json::to_string(&self.experiment_ref)
            .map_err(|error| napi::Error::from_reason(error.to_string()))
    }

    /// Name the Run was started with.
    #[napi(getter)]
    pub fn run_name(&self) -> Option<String> {
        self.run_name.clone()
    }

    /// Queue a JSON array of metric samples, or a JSON name-to-value
    /// mapping sharing `options_json`'s `step` and `timestamp`; all or none.
    #[napi]
    pub fn log_metrics(
        &self,
        metrics_json: String,
        options_json: Option<String>,
    ) -> Option<NativeWyrdError> {
        self.queue(|run| run.log_metrics(&metrics(&metrics_json, options_json.as_deref())?))
    }

    /// Queue a JSON array of parameters, all or none.
    #[napi]
    pub fn log_parameters(&self, parameters_json: String) -> Option<NativeWyrdError> {
        self.queue(|run| {
            run.log_parameters(&decode::<Vec<Parameter>>("parameters", &parameters_json)?)
        })
    }

    /// Queue a JSON object of labels, all or none.
    #[napi]
    pub fn set_labels(&self, labels_json: String) -> Option<NativeWyrdError> {
        self.queue(|run| {
            run.set_labels(&decode::<BTreeMap<String, String>>("labels", &labels_json)?)
        })
    }

    /// Queue a new description; `null` clears it.
    #[napi]
    pub fn set_description(&self, description: Option<String>) -> Option<NativeWyrdError> {
        self.queue(|run| run.set_description(description))
    }

    /// Attach a local file or directory, or an exact Artifact given as JSON.
    ///
    /// # Errors
    /// Returns a napi error only when the reference cannot be serialized.
    #[napi]
    pub fn log_artifact<'env>(
        &self,
        env: &'env Env,
        local_path: Option<String>,
        card_json: Option<String>,
        path: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let run_id = self.run_id.clone();
        self.publish(env, async move |run| {
            let source = match (local_path, card_json) {
                (_, Some(card)) => ArtifactSource::Card(decode("artifact", &card)?),
                (Some(local), None) => ArtifactSource::Path(local.into()),
                (None, None) => {
                    return Err(WyrdError::experiment_invalid_input(
                        "artifact",
                        "a local path or an exact Artifact reference is required",
                    ));
                }
            };
            on_open(&run, &run_id, async |run| {
                run.log_artifact(source, path.as_deref()).await
            })
            .await
        })
    }

    /// Publish rendered PNG or JPEG bytes at `path`.
    ///
    /// # Errors
    /// Returns a napi error only when the reference cannot be serialized.
    #[napi]
    pub fn log_plot<'env>(
        &self,
        env: &'env Env,
        image: Buffer,
        path: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let run_id = self.run_id.clone();
        let image = image.to_vec();
        self.publish(env, async move |run| {
            on_open(&run, &run_id, async |run| run.log_plot(&image, &path).await).await
        })
    }

    /// Publish the rendered PNG or JPEG image file `file` at `path`; the
    /// shared client reads it off the JavaScript thread.
    ///
    /// # Errors
    /// Returns a napi error only when the reference cannot be serialized.
    #[napi]
    pub fn log_plot_file<'env>(
        &self,
        env: &'env Env,
        file: String,
        path: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let run_id = self.run_id.clone();
        self.publish(env, async move |run| {
            on_open(&run, &run_id, async |run| {
                run.log_plot_file(&file, &path).await
            })
            .await
        })
    }

    /// Publish `text` at `path`.
    ///
    /// # Errors
    /// Returns a napi error only when the reference cannot be serialized.
    #[napi]
    pub fn log_text<'env>(
        &self,
        env: &'env Env,
        text: String,
        path: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let run_id = self.run_id.clone();
        self.publish(env, async move |run| {
            on_open(&run, &run_id, async |run| run.log_text(&text, &path).await).await
        })
    }

    /// Publish a JSON document at a `.json` `path`.
    ///
    /// # Errors
    /// Returns a napi error only when the reference cannot be serialized.
    #[napi]
    pub fn log_json<'env>(
        &self,
        env: &'env Env,
        value_json: String,
        path: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let run_id = self.run_id.clone();
        self.publish(env, async move |run| {
            let value: serde_json::Value = decode("json.value", &value_json)?;
            on_open(&run, &run_id, async |run| run.log_json(&value, &path).await).await
        })
    }

    /// Append the rows of one Arrow IPC stream to the table output `name`,
    /// batch by batch: every batch of a chunked Table, or none for a typed
    /// empty one, which still binds the output.
    ///
    /// # Errors
    /// Returns a napi error when the bytes are not an Arrow IPC stream or the
    /// output cannot be serialized.
    #[napi]
    pub fn log_table<'env>(
        &self,
        env: &'env Env,
        name: String,
        batch_ipc: Buffer,
        layout_json: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let run_id = self.run_id.clone();
        let batches = table_batches(&batch_ipc)?;
        self.publish(env, async move |run| {
            let mut layout = layout_json
                .map(|layout| decode::<PhysicalLayoutWire>("table.layout", &layout))
                .transpose()?;
            on_open(&run, &run_id, async |run| {
                // Each batch is one append; one refused after others were
                // accepted is the explicit partial failure the shared client
                // reports, and the layout is checked once, with the first.
                let mut output = None;
                for batch in &batches {
                    output = Some(run.log_table(&name, batch, layout.take()).await?);
                }
                output.ok_or_else(|| WyrdError::internal("a table always has a batch"))
            })
            .await
        })
    }

    /// Append portable rows, given as `{columns, rows}` JSON of scalar or
    /// null cells, to the table output `name`, typed by the schema of
    /// `schema_ipc` or inferred from the cells.
    ///
    /// # Errors
    /// Returns a napi error when `schema_ipc` is not an Arrow IPC stream; the
    /// promise resolves the shared client's row, typing, name, layout and
    /// delivery errors.
    #[napi]
    pub fn log_table_rows<'env>(
        &self,
        env: &'env Env,
        name: String,
        rows_json: String,
        schema_ipc: Option<Buffer>,
        layout_json: Option<String>,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let run_id = self.run_id.clone();
        let schema = schema_ipc
            .map(|ipc| table_batches(&ipc).map(|batches| batches[0].schema()))
            .transpose()?;
        self.publish(env, async move |run| {
            let rows = decode::<TableRows>("data", &rows_json)?;
            let batch = TableData::new(rows.columns, rows.rows)?.to_batch(schema)?;
            let layout = layout_json
                .map(|layout| decode::<PhysicalLayoutWire>("table.layout", &layout))
                .transpose()?;
            on_open(&run, &run_id, async |run| {
                run.log_table(&name, &batch, layout).await
            })
            .await
        })
    }

    /// Link an exact Card, given as JSON, as an `input` or `output`; with
    /// `data_only` it must be a Data Card.
    ///
    /// # Errors
    /// Returns a napi error only when the reference cannot be serialized.
    #[napi]
    pub fn log_card<'env>(
        &self,
        env: &'env Env,
        card_json: String,
        role: String,
        context: Option<String>,
        data_only: bool,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let run_id = self.run_id.clone();
        self.publish(env, async move |run| {
            let card: CardRef = decode("card", &card_json)?;
            let role: CardRole = decode("role", &serde_json::Value::from(role).to_string())?;
            on_open(&run, &run_id, async |run| {
                if data_only {
                    run.log_data(card, role, context.as_deref()).await
                } else {
                    run.log_card(card, role, context.as_deref()).await
                }
            })
            .await
        })
    }

    /// Deliver every queued record, then end the Run with `status`.
    ///
    /// The handle is closed afterwards whether or not the end succeeded; a
    /// Run whose final delivery failed stays running and resumable. A status
    /// that is not terminal is refused before the handle closes. After a
    /// successful end, the same request is repeated to the server without
    /// draining: the same status returns the ended Run, another conflicts.
    ///
    /// # Errors
    /// Returns a napi error only when the ended Run cannot be serialized.
    #[napi]
    pub fn end<'env>(
        &self,
        env: &'env Env,
        status: String,
    ) -> napi::Result<PromiseRaw<'env, NativeLifecycleResult>> {
        let run_id = self.run_id.clone();
        let ended = Arc::clone(&self.ended);
        self.publish(env, async move |run| {
            let status: RunStatus = decode("status", &serde_json::Value::from(status).to_string())?;
            if status == RunStatus::Running {
                return Err(WyrdError::experiment_invalid_input(
                    "status",
                    "a Run ends finished, failed or killed",
                ));
            }
            let Some(open) = run.write().await.take() else {
                let experiments = ended.get().ok_or_else(|| closed(&run_id))?;
                return experiments.end_run(&run_id, status).await;
            };
            let experiments = open.experiments();
            let summary = open.end(status).await?;
            ended.get_or_init(|| experiments);
            Ok(summary)
        })
    }
}
