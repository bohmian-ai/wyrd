//! Experiment tracking over plain HTTP: the typed request documents and
//! stable errors a caller without an SDK depends on.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use arrow::array::{ArrayRef, Float64Array, StringArray};
use arrow::record_batch::RecordBatch;
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, Response, StatusCode, header};
use axum::response::IntoResponse;
use serde_json::{Value, json};
use uuid::Uuid;
use wyrd_client::WyrdClient;
use wyrd_client::bifrost::{
    Bifrost, BifrostGrpcTransport, BifrostIngestSink, BifrostOptions, BifrostTransportConfig,
    IngestTransport, QueryParam,
};
use wyrd_client::config::ClientConfig;
use wyrd_client::experiments::{
    EndRunRequest, ExperimentSelector, Experiments, HardwareMeasurement, Metric,
    MetricHistoryQuery, Parameter, RecordRunRequest, ResumeRun, RunArtifact, RunArtifactsQuery,
    RunId, RunQuery, RunRecord, RunStatus, StartRun,
};
use wyrd_client::transport::{GrpcConfig, HttpConfig};
use wyrd_queue::{ClientByteGuard, DurableBatchAck, QueueConfig, SealedBatch, SinkError};
use wyrd_spec::error::WyrdError;
use wyrd_testing::WyrdTestServer;

use super::query::ServerJourneyError;

/// How long a read may take to show records the server accepted.
const VISIBLE: Duration = Duration::from_secs(60);

/// Send one tracking request as `token` and return its status and JSON body.
///
/// `path` is relative to the Run collection; a `body` makes it a POST.
///
/// # Errors
/// Returns the request, router, or body-decoding failure.
async fn call(
    server: &WyrdTestServer,
    token: Option<&str>,
    path: &str,
    body: Option<&Value>,
) -> Result<(StatusCode, Value), ServerJourneyError> {
    let request = Request::builder()
        .method(if body.is_some() { "POST" } else { "GET" })
        .uri(format!("/v1/tenants/test-tenant-1/experiments/runs{path}"))
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))?;
    let response = match token {
        Some(token) => server.oneshot_authenticated(token, request).await?,
        None => server.oneshot(request).await?,
    };
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

/// Start a trial of `http-ranking` as `token`, record `auc` as its score,
/// end it when `finish`, and return its Run id. `mark` makes its retry
/// identities distinct.
///
/// # Errors
/// Returns the request failure or a response without a Run id.
async fn trial(
    server: &WyrdTestServer,
    token: &str,
    mark: char,
    auc: f64,
    finish: bool,
) -> Result<String, ServerJourneyError> {
    let key = |step: u8| format!("01a1fc00-0000-7000-8000-00000000{mark}{mark}0{step}");
    let start = json!({"idempotency_key": key(1), "experiment": "http-ranking"});
    let (_, started) = call(server, Some(token), "", Some(&start)).await?;
    let run_id = started["run_id"].as_str().ok_or("a Run id")?.to_owned();
    let batch = json!({
        "idempotency_key": key(2),
        "metrics": [{"name": "auc", "value": auc, "step": 1, "timestamp": "2026-11-20T00:00:00Z"}],
    });
    let (status, accepted) = call(
        server,
        Some(token),
        &format!("/{run_id}/records"),
        Some(&batch),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    if finish {
        let end = json!({"idempotency_key": key(3), "status": "finished"});
        let (status, ended) =
            call(server, Some(token), &format!("/{run_id}/end"), Some(&end)).await?;
        assert_eq!(status, StatusCode::OK, "{ended}");
    }
    Ok(run_id)
}

/// A caller with only HTTP starts a trial, repeats a recording request,
/// ends the Run and reads it back: the repeated request records once,
/// other content under its retry identity conflicts, a caller without
/// a token or without write permission records nothing, ending again
/// succeeds only with the same status, and a ranked search pages the
/// complete trials one at a time.
///
/// # Errors
/// Returns the server, bootstrap, or request failure.
///
/// # Panics
/// Panics when a response differs from the story.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn a_plain_http_caller_records_and_reads_a_trial() -> Result<(), ServerJourneyError> {
    let server = WyrdTestServer::start_bound().await?;
    let editor = server
        .bootstrap_user("http-tracking-editor", &["editor"])
        .await?;
    let viewer = server
        .bootstrap_user("http-tracking-viewer", &["viewer"])
        .await?;
    let editor = editor.jwt().ok_or("a user carries a token")?;
    let viewer = viewer.jwt().ok_or("a user carries a token")?;

    let start = json!({
        "idempotency_key": "01a1fc00-0000-7000-8000-0000000000a1",
        "experiment": "http-ranking",
        "run_name": "over-http",
    });
    let (status, _) = call(&server, None, "", Some(&start)).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, started) = call(&server, Some(editor), "", Some(&start)).await?;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run_id"].as_str().ok_or("a Run id")?.to_owned();
    let (_, again) = call(&server, Some(editor), "", Some(&start)).await?;
    assert_eq!(
        again["run_id"],
        run_id.as_str(),
        "a repeated start is the same Run"
    );

    // A request the contract does not describe is refused, not ignored.
    let mut unknown = start.clone();
    unknown["flush"] = json!(true);
    let (status, problem) = call(&server, Some(editor), "", Some(&unknown)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
    assert_eq!(problem["code"], "WYRD_SPEC_400_VALIDATION");

    let mut batch = json!({
        "idempotency_key": "01a1fc00-0000-7000-8000-0000000000a2",
        "parameters": [{"name": "max_depth", "value": {"type": "int", "value": 8}}],
        "metrics": [{
            "name": "auc",
            "value": 0.9,
            "step": 1,
            "timestamp": "2026-11-20T00:00:00Z",
        }],
    });
    let records = format!("/{run_id}/records");
    let (status, problem) = call(&server, Some(viewer), &records, Some(&batch)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(problem["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    for _ in 0..2 {
        let (status, accepted) = call(&server, Some(editor), &records, Some(&batch)).await?;
        assert_eq!(status, StatusCode::OK, "{accepted}");
    }
    batch["metrics"][0]["value"] = json!(0.1);
    let (status, problem) = call(&server, Some(editor), &records, Some(&batch)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(problem["code"], "WYRD_EXPERIMENT_409_REQUEST_CONFLICT");

    // Raw HTTP recording keeps field/type validation without a server
    // cross-record parameter-value conflict guard; first-recorded value wins on readback.
    let changed_param = json!({
        "idempotency_key": "01a1fc00-0000-7000-8000-0000000000a9",
        "parameters": [{"name": "max_depth", "value": {"type": "int", "value": 12}}],
    });
    let (status, accepted) = call(&server, Some(editor), &records, Some(&changed_param)).await?;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let invalid_param = json!({
        "idempotency_key": "01a1fc00-0000-7000-8000-0000000000aa",
        "parameters": [{"name": "", "value": {"type": "int", "value": 1}}],
    });
    let (status, problem) = call(&server, Some(editor), &records, Some(&invalid_param)).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(problem["code"], "WYRD_EXPERIMENT_422_INVALID_INPUT");

    let end = json!({
        "idempotency_key": "01a1fc00-0000-7000-8000-0000000000a3",
        "status": "finished",
    });
    let (status, ended) =
        call(&server, Some(editor), &format!("/{run_id}/end"), Some(&end)).await?;
    assert_eq!(
        (status, &ended["status"]),
        (StatusCode::OK, &json!("finished"))
    );

    // The viewer reads the finished Run once its final status and records are visible:
    // the repeated and refused requests left one sample, and first-recorded parameter wins.
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let (status, record) = call(&server, Some(viewer), &format!("/{run_id}"), None).await?;
        if status == StatusCode::OK
            && record["status"] == "finished"
            && record["parameters"]["max_depth"] == json!({"type": "int", "value": 8})
            && record["metrics"]
                .as_array()
                .is_some_and(|metrics| !metrics.is_empty())
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the Run never read back finished with its records: {status} {record}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (status, history) = call(
        &server,
        Some(viewer),
        &format!("/{run_id}/metrics/auc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{history}");
    let points = history["items"].as_array().ok_or("a page of points")?;
    assert_eq!(points.len(), 1, "{history}");
    assert_eq!(points[0]["value"], 0.9);

    let query = json!({
        "experiment": "http-ranking",
        "statuses": ["finished"],
        "metrics": [{"name": "auc", "op": "gt", "value": 0.5}],
    });
    let (status, found) = call(&server, Some(viewer), "/search", Some(&query)).await?;
    assert_eq!(status, StatusCode::OK, "{found}");
    let runs = found["items"].as_array().ok_or("a page of Runs")?;
    assert_eq!(runs.len(), 1, "{found}");
    assert_eq!(runs[0]["run_id"], run_id.as_str());

    // Ending again with the status the Run has succeeds; another conflicts.
    let ending = format!("/{run_id}/end");
    let mut again = end.clone();
    again["idempotency_key"] = json!("01a1fc00-0000-7000-8000-0000000000a4");
    let (status, replayed) = call(&server, Some(editor), &ending, Some(&again)).await?;
    assert_eq!(status, StatusCode::OK, "{replayed}");
    assert_eq!(replayed["ended_at"], ended["ended_at"]);
    again["status"] = json!("failed");
    let (status, problem) = call(&server, Some(editor), &ending, Some(&again)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(problem["code"], "WYRD_EXPERIMENT_409_STATUS_CONFLICT");

    // A weaker finished trial and a stronger one still running: ranked by
    // their latest score, only finished trials page when filtered to finished,
    // one Run a page.
    let runner_up = trial(&server, editor, 'b', 0.6, true).await?;
    let unfinished = trial(&server, editor, 'c', 0.99, false).await?;
    let mut ranked = json!({
        "experiment": "http-ranking",
        "statuses": ["finished"],
        "sort": {"by": "metric", "name": "auc", "direction": "desc"},
        "limit": 1,
    });
    let deadline = tokio::time::Instant::now() + VISIBLE;
    let mut pages = Vec::new();
    while pages != [run_id.as_str(), runner_up.as_str()] {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the finished trials never ranked: {pages:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        pages.clear();
        ranked["cursor"] = Value::Null;
        loop {
            let (status, page) = call(&server, Some(viewer), "/search", Some(&ranked)).await?;
            assert_eq!(status, StatusCode::OK, "{page}");
            let items = page["items"].as_array().ok_or("a page of Runs")?;
            assert!(items.len() <= 1, "{page}");
            pages.extend(
                items
                    .iter()
                    .filter_map(|run| run["run_id"].as_str().map(str::to_owned)),
            );
            match page.get("next_cursor") {
                Some(next) => ranked["cursor"] = next.clone(),
                None => break,
            }
        }
    }

    // Without the finished filter, the running trial ranks first once visible;
    // a cursor continues only the search that returned it.
    ranked["cursor"] = Value::Null;
    ranked.as_object_mut().expect("object").remove("statuses");
    let deadline = tokio::time::Instant::now() + VISIBLE;
    let first = loop {
        let (status, first) = call(&server, Some(viewer), "/search", Some(&ranked)).await?;
        assert_eq!(status, StatusCode::OK, "{first}");
        if first["items"]
            .as_array()
            .and_then(|items| items.first())
            .and_then(|r| r["run_id"].as_str())
            == Some(unfinished.as_str())
        {
            break first;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the running trial never ranked first: {first}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    ranked["cursor"] = first["next_cursor"].clone();
    ranked["statuses"] = json!(["finished"]);
    let (status, problem) = call(&server, Some(viewer), "/search", Some(&ranked)).await?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(problem["details"]["field"], "cursor");

    server.shutdown().await?;
    Ok(())
}

/// The real gRPC transport with two deterministic faults at the ingest seam:
/// the first output batch is committed but its acknowledgement is lost once,
/// and the third batch is refused.
struct FaultingTransport {
    /// The authenticated real gRPC transport under test.
    inner: BifrostGrpcTransport,
    /// Batch ids seen at the seam, one entry per attempt.
    attempts: Mutex<Vec<[u8; 16]>>,
}

impl FaultingTransport {
    /// The distinct batch ids seen, in first-attempt order, each with its
    /// number of attempts.
    ///
    /// # Panics
    /// Panics if the attempt recorder mutex is poisoned.
    fn batches(&self) -> Vec<([u8; 16], usize)> {
        let attempts = self.attempts.lock().expect("attempt recorder");
        let mut batches: Vec<([u8; 16], usize)> = Vec::new();
        for id in attempts.iter() {
            match batches.iter_mut().find(|(seen, _)| seen == id) {
                Some((_, count)) => *count += 1,
                None => batches.push((*id, 1)),
            }
        }
        batches
    }
}

#[async_trait]
impl IngestTransport<ClientByteGuard> for FaultingTransport {
    /// Forward the exact batch, losing the first batch's first acknowledgement
    /// after the server committed it and refusing the third batch.
    ///
    /// # Errors
    /// The injected faults, or the real transport's outcome.
    ///
    /// # Panics
    /// Panics if the attempt recorder mutex is poisoned.
    async fn insert_batch(
        &self,
        batch: &SealedBatch<ClientByteGuard>,
    ) -> Result<DurableBatchAck, SinkError> {
        self.attempts
            .lock()
            .expect("attempt recorder")
            .push(batch.batch_id);
        let batches = self.batches();
        let position = batches
            .iter()
            .position(|(id, _)| *id == batch.batch_id)
            .expect("the batch was just recorded");
        if position == 2 {
            return Err(SinkError::Terminal(WyrdError::internal(
                "injected ingest failure",
            )));
        }
        let ack = IngestTransport::insert_batch(&self.inner, batch).await?;
        if position == 0 && batches[0].1 == 1 {
            return Err(SinkError::Retryable(WyrdError::ServiceUnavailable {
                message: "injected lost acknowledgement".to_owned(),
                details: json!({}),
            }));
        }
        Ok(ack)
    }
}

/// An SDK client of a new tenant administrator `name` over HTTP and gRPC.
///
/// # Errors
/// Returns the bootstrap or client configuration failure.
async fn sdk_client(server: &WyrdTestServer, name: &str) -> Result<WyrdClient, ServerJourneyError> {
    sdk_client_over(server, name, server.base_url().ok_or("an HTTP URL")?).await
}

/// An SDK client of a new tenant administrator `name` whose HTTP requests go
/// to `base_url` and whose gRPC goes straight to the server.
///
/// # Errors
/// Returns the bootstrap or client configuration failure.
async fn sdk_client_over(
    server: &WyrdTestServer,
    name: &str,
    base_url: &str,
) -> Result<WyrdClient, ServerJourneyError> {
    let writer = server
        .bootstrap_service_in_tenant(server.data_tenant_id(), name, &["admin"])
        .await?;
    Ok(WyrdClient::with_config(ClientConfig {
        grpc: GrpcConfig {
            endpoint: server.grpc_url().ok_or("a gRPC URL")?,
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: base_url.to_owned(),
            ..HttpConfig::default()
        },
        credential: Some(writer.api_key().ok_or("a machine API key")?.clone()),
        ..ClientConfig::default()
    })?)
}

/// Read `run_id` until `ready` accepts the record.
///
/// # Errors
/// Returns the read failure.
///
/// # Panics
/// Panics when no record is accepted within [`VISIBLE`].
async fn read_until(
    experiments: &Experiments,
    run_id: &RunId,
    ready: impl Fn(&RunRecord) -> bool,
) -> Result<RunRecord, ServerJourneyError> {
    let deadline = Instant::now() + VISIBLE;
    loop {
        match experiments.get_run(run_id).await {
            Ok(record) if ready(&record) => return Ok(record),
            Ok(record) => {
                assert!(
                    Instant::now() < deadline,
                    "Run {run_id} never got there: {record:?}"
                );
            }
            Err(error) if error.code() == "WYRD_EXPERIMENT_404_RUN_NOT_FOUND" => {
                assert!(
                    Instant::now() < deadline,
                    "Run {run_id} never became visible: {error}"
                );
            }
            Err(error) => return Err(error.into()),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// List artifacts of `run_id` until `ready` accepts the page.
///
/// # Errors
/// Returns the read failure.
///
/// # Panics
/// Panics when no artifact list is accepted within [`VISIBLE`].
async fn artifacts_until(
    experiments: &Experiments,
    run_id: &RunId,
    ready: impl Fn(&[RunArtifact]) -> bool,
) -> Result<Vec<RunArtifact>, ServerJourneyError> {
    let deadline = Instant::now() + VISIBLE;
    loop {
        match experiments
            .list_artifacts(run_id, &RunArtifactsQuery::default())
            .await
        {
            Ok(page) if ready(&page.items) => return Ok(page.items),
            Ok(page) => {
                assert!(
                    Instant::now() < deadline,
                    "Run {run_id} artifacts never got there: {:?}",
                    page.items
                );
            }
            Err(error) if error.code() == "WYRD_EXPERIMENT_404_RUN_NOT_FOUND" => {
                assert!(
                    Instant::now() < deadline,
                    "Run {run_id} never became visible: {error}"
                );
            }
            Err(error) => return Err(error.into()),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Output row counts of one Run.
#[derive(Debug, serde::Deserialize)]
struct Counted {
    /// Visible rows.
    rows: i64,
    /// Distinct labels among them.
    labels: i64,
}

/// `rows` labelled predictions, `row-000000` onward.
///
/// # Errors
/// Returns the batch assembly failure.
fn predictions(rows: usize) -> Result<RecordBatch, ServerJourneyError> {
    let labels: ArrayRef = Arc::new(StringArray::from_iter_values(
        (0..rows).map(|row| format!("row-{row:06}")),
    ));
    let scores: ArrayRef = Arc::new(Float64Array::from_iter_values(
        (0..rows).map(|row| f64::from(u32::try_from(row).unwrap_or(u32::MAX))),
    ));
    Ok(RecordBatch::try_from_iter([
        ("label", labels),
        ("score", scores),
    ])?)
}

/// A large output is delivered in several transport batches. A replayed
/// accepted batch counts once, a later refused batch keeps the accepted ones
/// and stops the Run from finishing, a failed end retains the accepted total,
/// and calling again is a new append.
///
/// # Errors
/// Returns the server, bootstrap, or request failure.
///
/// # Panics
/// Panics when a batch is counted twice or lost, the failure is hidden, or
/// the Run finishes after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn partial_table_output_delivery_keeps_accepted_batches() -> Result<(), ServerJourneyError> {
    let server = WyrdTestServer::start_bound().await?;
    let client = sdk_client(&server, "table-output-writer").await?;
    let transport = Arc::new(FaultingTransport {
        inner: BifrostGrpcTransport::connect_with_config(
            &client,
            BifrostTransportConfig::with_max_frame_retries(1),
        )
        .await?,
        attempts: Mutex::new(Vec::new()),
    });
    let faulted = Bifrost::with_sink(
        &client,
        None,
        Arc::new(BifrostIngestSink::new(transport.clone())),
        QueueConfig::default(),
    );
    let experiments = Experiments::connect_with(&client).await?;
    let reader = Bifrost::connect_with(&client, BifrostOptions::default()).await?;
    let counted = async |table: &str, run_id: &RunId| -> Result<Counted, ServerJourneyError> {
        let rows: Vec<Counted> = reader
            .sql_as(
                &format!(
                    "SELECT count(*) AS rows, count(DISTINCT label) AS labels \
                       FROM {table} WHERE run_id = $1"
                ),
                &[QueryParam::String(run_id.to_string())],
            )
            .await?;
        rows.into_iter().next().ok_or_else(|| "a count row".into())
    };

    let run = experiments
        .start_run(StartRun::builder("delivery").run_name("faulted").build()?)
        .await?
        .with_bifrost(faulted);
    let run_id = run.run_id().clone();
    let total = 200_000;
    let error = run
        .log_table("predictions", &predictions(total)?, None)
        .await
        .expect_err("the refused batch surfaces");
    assert!(
        error.to_string().contains("injected ingest failure"),
        "{error}"
    );
    let batches = transport.batches();
    assert!(batches.len() >= 3, "the output spans batches: {batches:?}");
    assert_eq!(
        batches[0].1, 2,
        "the lost acknowledgement resent one identity"
    );
    assert!(batches[1..].iter().all(|(_, attempts)| *attempts == 1));
    run.log_metric(Metric::new("loss", 0.1)?)
        .expect_err("recording stopped with the failure");
    run.end(RunStatus::Finished)
        .await
        .expect_err("a failed delivery cannot finish the Run");

    // Cleanup ends the Run failed; the accepted batches stay and count once.
    experiments
        .resume_run(&run_id, ResumeRun::default())
        .await?
        .end(RunStatus::Failed)
        .await?;
    let record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Failed
    })
    .await?;
    assert_eq!(record.summary.status, RunStatus::Failed);
    let artifacts = artifacts_until(&experiments, &run_id, |items| !items.is_empty()).await?;
    let table_name = artifacts
        .iter()
        .find_map(|artifact| match artifact {
            RunArtifact::Table {
                path, table_name, ..
            } if path == "predictions" => Some(table_name.clone()),
            _ => None,
        })
        .ok_or("a recorded table artifact")?;
    let visible = counted(&table_name, &run_id).await?;
    assert_eq!(
        visible.rows, visible.labels,
        "no accepted row is duplicated"
    );
    assert!(
        0 < visible.rows && visible.rows < i64::try_from(total)?,
        "only the accepted batches remain: {visible:?}"
    );

    // Calling again is a new append, never a replay of the earlier call.
    let again = experiments
        .start_run(StartRun::builder("delivery").run_name("repeated").build()?)
        .await?;
    let small = predictions(3)?;
    let first = again.log_table("predictions", &small, None).await?;
    assert_eq!(again.log_table("predictions", &small, None).await?, first);
    let registered = again
        .log_table("registered-only", &predictions(0)?, None)
        .await?;
    let again_id = again.run_id().clone();
    again.end(RunStatus::Finished).await?;
    let repeated = counted(&first.table_name, &again_id).await?;
    assert_eq!((repeated.rows, repeated.labels), (6, 3));
    let again_artifacts =
        artifacts_until(&experiments, &again_id, |items| items.len() == 2).await?;

    // Large rows clustered at the end still fit: an oversized slice is split.
    let clustered = experiments
        .start_run(
            StartRun::builder("delivery")
                .run_name("clustered")
                .build()?,
        )
        .await?;
    let labels: ArrayRef = Arc::new(StringArray::from_iter_values((0..1_000).map(|row| {
        let label = format!("row-{row:06}");
        if row < 950 {
            label
        } else {
            label + &"x".repeat(400_000)
        }
    })));
    let scores: ArrayRef = Arc::new(Float64Array::from_iter_values((0..1_000).map(f64::from)));
    let wide = clustered
        .log_table(
            "clustered",
            &RecordBatch::try_from_iter([("label", labels), ("score", scores)])?,
            None,
        )
        .await?;
    let clustered_id = clustered.run_id().clone();
    clustered.end(RunStatus::Finished).await?;
    let delivered = counted(&wide.table_name, &clustered_id).await?;
    assert_eq!((delivered.rows, delivered.labels), (1_000, 1_000));
    let mut table_refs: Vec<(&str, &str)> = again_artifacts
        .iter()
        .filter_map(|artifact| match artifact {
            RunArtifact::Table {
                path, table_name, ..
            } => Some((path.as_str(), table_name.as_str())),
            RunArtifact::File { .. } => None,
        })
        .collect();
    table_refs.sort_unstable();
    assert_eq!(
        table_refs,
        [
            ("predictions", first.table_name.as_str()),
            ("registered-only", registered.table_name.as_str()),
        ]
    );
    assert_eq!(counted(&registered.table_name, &again_id).await?.rows, 0);
    server.shutdown().await?;
    Ok(())
}

/// A Run that recorded parameters, metrics, hardware, an association and
/// native table rows is complete once Bifrost shows all of it through its
/// close. Its terminal snapshot keeps each output's reference and total, an
/// empty output totalling zero. Ending again with the same status keeps
/// that snapshot and later records are refused. A Run whose output rows
/// never arrive stays pending, and a complete-only page leaves it out before
/// it is cut. Once the PostgreSQL coordination row is gone, the Run, its
/// history, its search and its output rows still read from Bifrost alone.
///
/// # Errors
/// Returns the server, bootstrap, or request failure.
///
/// # Panics
/// Panics when completeness, the snapshot, the search page, or a read after
/// the coordination row is removed differs from the story.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn completion_is_established_from_bifrost_alone() -> Result<(), ServerJourneyError> {
    let server = WyrdTestServer::start_bound().await?;
    let client = sdk_client(&server, "completion-writer").await?;
    let experiments = Experiments::connect_with(&client).await?;
    let run = experiments
        .start_run(StartRun::builder("closing").run_name("complete").build()?)
        .await?;
    let run_id = run.run_id().clone();
    let experiment = run.experiment_ref().clone();
    run.log_parameter(Parameter::new("seed", 7_i64)?)?;
    run.log_metric(Metric::new("loss", 0.5)?)?;
    run.log_card(experiment.clone()).await?;
    let mut sampled: RecordRunRequest =
        serde_json::from_value(json!({ "idempotency_key": Uuid::now_v7() }))?;
    sampled.hardware_measurements = vec![HardwareMeasurement {
        name: "cpu.utilization".to_owned(),
        value: 0.5,
        observed_at: chrono::Utc::now(),
    }];
    experiments.record(&run_id, &sampled).await?;
    let scored = run.log_table("predictions", &predictions(3)?, None).await?;
    let empty = run.log_table("empty", &predictions(0)?, None).await?;
    run.end(RunStatus::Finished).await?;

    let record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished
            && record.summary.parameters.contains_key("seed")
            && !record.summary.metrics.is_empty()
            && !record.cards.is_empty()
    })
    .await?;
    let artifacts = artifacts_until(&experiments, &run_id, |items| items.len() == 2).await?;
    let mut tables: Vec<(&str, &str)> = artifacts
        .iter()
        .filter_map(|artifact| match artifact {
            RunArtifact::Table {
                path, table_uid, ..
            } => Some((path.as_str(), table_uid.as_str())),
            RunArtifact::File { .. } => None,
        })
        .collect();
    tables.sort_unstable();
    assert_eq!(
        tables,
        [
            ("empty", empty.table_uid.as_str()),
            ("predictions", scored.table_uid.as_str()),
        ]
    );

    // Ending again with the same status keeps the record; nothing more records.
    experiments
        .end(
            &run_id,
            &EndRunRequest {
                idempotency_key: Uuid::now_v7(),
                status: RunStatus::Finished,
            },
        )
        .await?;
    let mut late: RecordRunRequest =
        serde_json::from_value(json!({ "idempotency_key": Uuid::now_v7() }))?;
    late.metrics = vec![Metric::new("loss", 0.1)?];
    experiments
        .record(&run_id, &late)
        .await
        .expect_err("an ended Run records nothing more");
    assert_eq!(experiments.get_run(&run_id).await?, record);

    let newest = RunQuery {
        experiment: Some(ExperimentSelector::Exact(experiment)),
        limit: Some(1),
        ..RunQuery::default()
    };
    let found = async || -> Result<Vec<RunId>, ServerJourneyError> {
        Ok(experiments
            .search_runs(&newest)
            .await?
            .items
            .into_iter()
            .map(|run| run.run_id)
            .collect())
    };
    assert_eq!(found().await?, std::slice::from_ref(&run_id));

    // Without the coordination row every read still answers from Bifrost.
    let removed = sqlx::query("DELETE FROM wyrd.experiment_runs WHERE run_id = $1")
        .bind(Uuid::parse_str(&run_id.to_string())?)
        .execute(server.operator_pool().pool())
        .await?;
    assert_eq!(removed.rows_affected(), 1);
    assert_eq!(experiments.get_run(&run_id).await?, record);
    let history = experiments
        .get_metric_history(&run_id, "loss", &MetricHistoryQuery::default())
        .await?;
    assert_eq!(history.items.len(), 1);
    let after_delete = experiments
        .list_artifacts(&run_id, &RunArtifactsQuery::default())
        .await?;
    assert_eq!(after_delete.items.len(), 2);
    assert_eq!(found().await?, std::slice::from_ref(&run_id));
    let reader = Bifrost::connect_with(&client, BifrostOptions::default()).await?;
    let rows: Vec<Counted> = reader
        .sql_as(
            &format!(
                "SELECT count(*) AS rows, count(DISTINCT label) AS labels \
                   FROM {} WHERE run_id = $1",
                scored.table_name
            ),
            &[QueryParam::String(run_id.to_string())],
        )
        .await?;
    assert_eq!(
        rows.first().map(|count| (count.rows, count.labels)),
        Some((3, 3))
    );
    server.shutdown().await?;
    Ok(())
}

/// A loopback HTTP proxy in front of the server that forwards every request
/// and loses the response to the first metric recording request the server
/// accepted, answering it the way the server answers a committed batch whose
/// acknowledgement timed out.
struct LostRecordResponse {
    /// The proxy's base URL.
    url: String,
    /// Signalled once the accepted response was lost.
    lost: Arc<Notify>,
    /// Retry identity of every metric recording attempt, in order.
    keys: Arc<Mutex<Vec<String>>>,
    /// The serving task.
    task: tokio::task::JoinHandle<()>,
}

impl LostRecordResponse {
    /// Start the proxy in front of `upstream`.
    ///
    /// # Errors
    /// Returns the listener failure.
    async fn start(upstream: &str) -> Result<Self, ServerJourneyError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let lost = Arc::new(Notify::new());
        let keys = Arc::new(Mutex::new(Vec::new()));
        let state = (
            reqwest::Client::new(),
            upstream.trim_end_matches('/').to_owned(),
            Arc::clone(&lost),
            Arc::clone(&keys),
        );
        let app = axum::Router::new().fallback(move |request: Request<Body>| {
            let (forward, upstream, lost, keys) = state.clone();
            async move { Self::forward(&forward, &upstream, &lost, &keys, request).await }
        });
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            url,
            lost,
            keys,
            task,
        })
    }

    /// Forward `request` to `upstream` and return its response, except the
    /// first accepted metric recording, whose response is replaced by the
    /// retryable writer-unavailable answer.
    ///
    /// # Panics
    /// Panics if the identity recorder mutex is poisoned.
    async fn forward(
        forward: &reqwest::Client,
        upstream: &str,
        lost: &Notify,
        keys: &Mutex<Vec<String>>,
        request: Request<Body>,
    ) -> Response<Body> {
        let (parts, body) = request.into_parts();
        let Ok(body) = axum::body::to_bytes(body, usize::MAX).await else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
        let mut sent = forward
            .request(parts.method.clone(), format!("{upstream}{path}"))
            .body(body.clone());
        for (name, value) in &parts.headers {
            if name != header::HOST && name != header::CONTENT_LENGTH {
                sent = sent.header(name, value);
            }
        }
        let Ok(answered) = sent.send().await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let status = answered.status();
        let headers = answered.headers().clone();
        let Ok(bytes) = answered.bytes().await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let metric_key = parts
            .uri
            .path()
            .ends_with("/records")
            .then(|| serde_json::from_slice::<Value>(&body).ok())
            .flatten()
            .filter(|batch| batch["metrics"].as_array().is_some_and(|m| !m.is_empty()))
            .and_then(|batch| batch["idempotency_key"].as_str().map(str::to_owned));
        if let Some(key) = metric_key {
            let first = {
                let mut keys = keys.lock().expect("identity recorder");
                keys.push(key);
                keys.len() == 1
            };
            if first && status.is_success() {
                lost.notify_one();
                let problem = json!({
                    "type": "about:blank",
                    "title": "Bifrost writer unavailable",
                    "status": 503,
                    "code": "WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE",
                    "detail": "injected lost acknowledgement",
                });
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::CONTENT_TYPE, "application/problem+json")],
                    problem.to_string(),
                )
                    .into_response();
            }
        }
        let mut response = Response::builder().status(status.as_u16());
        for (name, value) in &headers {
            if name != header::TRANSFER_ENCODING && name != header::CONNECTION {
                response = response.header(name, value);
            }
        }
        response
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
    }
}

impl Drop for LostRecordResponse {
    /// Stop serving.
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A metric batch the server accepted but whose answer was lost is retried
/// once under its identity, even when the same handle publishes a table
/// output while that retry is pending: the metric is recorded once, the
/// output rows once, and the Run reads Complete.
///
/// # Errors
/// Returns the server, bootstrap, or request failure.
///
/// # Panics
/// Panics when the metric is recorded twice, the retry changes identity, or
/// the output rows or totals differ.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn a_lost_metric_answer_is_retried_once_around_a_table_output()
-> Result<(), ServerJourneyError> {
    let server = WyrdTestServer::start_bound().await?;
    let proxy = LostRecordResponse::start(server.base_url().ok_or("an HTTP URL")?).await?;
    let client = sdk_client_over(&server, "retrying-writer", &proxy.url).await?;
    let experiments = Experiments::connect_with(&client).await?;
    let run = experiments
        .start_run(
            StartRun::builder("retrying")
                .run_name("lost-answer")
                .build()?,
        )
        .await?;
    let run_id = run.run_id().clone();
    run.log_metric(Metric::new("loss", 0.25)?)?;
    // Periodic delivery sent the batch, the server accepted it, and the
    // handle holds it for retry.
    proxy.lost.notified().await;
    let output = run.log_table("predictions", &predictions(2)?, None).await?;
    run.end(RunStatus::Finished).await?;

    let _record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished && !record.summary.metrics.is_empty()
    })
    .await?;
    let history = experiments
        .get_metric_history(&run_id, "loss", &MetricHistoryQuery::default())
        .await?;
    assert_eq!(
        history.items.len(),
        1,
        "the metric records once: {history:?}"
    );
    let keys = proxy.keys.lock().expect("identity recorder").clone();
    assert!(keys.len() >= 2, "the lost answer was retried: {keys:?}");
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
    let artifacts = artifacts_until(&experiments, &run_id, |items| !items.is_empty()).await?;
    assert_eq!(
        artifacts
            .iter()
            .filter_map(|artifact| match artifact {
                RunArtifact::Table { table_uid, .. } => Some(table_uid.as_str()),
                RunArtifact::File { .. } => None,
            })
            .collect::<Vec<_>>(),
        [output.table_uid.as_str()]
    );
    let reader = Bifrost::connect_with(&client, BifrostOptions::default()).await?;
    let rows: Vec<Counted> = reader
        .sql_as(
            &format!(
                "SELECT count(*) AS rows, count(DISTINCT label) AS labels \
                   FROM {} WHERE run_id = $1",
                output.table_name
            ),
            &[QueryParam::String(run_id.to_string())],
        )
        .await?;
    assert_eq!(
        rows.first().map(|count| (count.rows, count.labels)),
        Some((2, 2))
    );
    drop(proxy);
    server.shutdown().await?;
    Ok(())
}

/// A plain HTTP caller can bind a Run output only to the table the tenant
/// catalog registered under that name: a binding naming another table's
/// identity, an unregistered identity or an unregistered table is refused
/// before anything is recorded, even claiming no rows, while a correct
/// zero-row binding still closes Complete.
///
/// # Errors
/// Returns the server, bootstrap, or request failure.
///
/// # Panics
/// Panics when a mismatched binding is accepted or recorded, or the valid
/// empty output does not close Complete.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn an_output_binding_must_name_the_registered_table() -> Result<(), ServerJourneyError> {
    let server = WyrdTestServer::start_bound().await?;
    let client = sdk_client(&server, "output-owner").await?;
    let experiments = Experiments::connect_with(&client).await?;
    let owner = experiments
        .start_run(
            StartRun::builder("http-outputs")
                .run_name("owner")
                .build()?,
        )
        .await?;
    let predictions_table = owner
        .log_table("predictions", &predictions(1)?, None)
        .await?;
    let calibration_table = owner
        .log_table("calibration", &predictions(1)?, None)
        .await?;
    owner.end(RunStatus::Finished).await?;
    let editor = server
        .bootstrap_user("http-output-editor", &["editor"])
        .await?;
    let editor = editor.jwt().ok_or("a user carries a token")?;

    let start = json!({"idempotency_key": Uuid::now_v7(), "experiment": "http-outputs"});
    let (status, started) = call(&server, Some(editor), "", Some(&start)).await?;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run_id"].as_str().ok_or("a Run id")?.to_owned();
    let records = format!("/{run_id}/records");
    let binding = |table_uid: &str, table_name: &str| {
        json!({
            "idempotency_key": Uuid::now_v7(),
            "artifacts": [{
                "kind": "table",
                "path": "predictions",
                "table_uid": table_uid,
                "table_name": table_name,
            }],
        })
    };
    let unregistered = Uuid::now_v7().to_string();
    for (table_uid, table_name) in [
        (
            calibration_table.table_uid.as_str(),
            predictions_table.table_name.as_str(),
        ),
        (unregistered.as_str(), predictions_table.table_name.as_str()),
        (
            predictions_table.table_uid.as_str(),
            "bifrost.datasets.never_registered",
        ),
    ] {
        let (status, problem) = call(
            &server,
            Some(editor),
            &records,
            Some(&binding(table_uid, table_name)),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{table_uid} {table_name}: {problem}"
        );
        assert_eq!(problem["code"], "WYRD_EXPERIMENT_422_INVALID_INPUT");
        assert_eq!(problem["details"]["field"], "artifacts.table_uid");
    }

    // The correct empty binding is accepted and reads back in artifacts.
    let (status, accepted) = call(
        &server,
        Some(editor),
        &records,
        Some(&binding(
            &predictions_table.table_uid,
            &predictions_table.table_name,
        )),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let end = json!({"idempotency_key": Uuid::now_v7(), "status": "finished"});
    let (status, ended) =
        call(&server, Some(editor), &format!("/{run_id}/end"), Some(&end)).await?;
    assert_eq!(status, StatusCode::OK, "{ended}");
    let run_id = RunId::from_string(run_id);
    let _record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await?;
    let artifacts = artifacts_until(&experiments, &run_id, |items| !items.is_empty()).await?;
    assert_eq!(
        artifacts
            .iter()
            .filter_map(|artifact| match artifact {
                RunArtifact::Table {
                    path, table_uid, ..
                } => Some((path.as_str(), table_uid.as_str())),
                RunArtifact::File { .. } => None,
            })
            .collect::<Vec<_>>(),
        [("predictions", predictions_table.table_uid.as_str())]
    );
    server.shutdown().await?;
    Ok(())
}

/// Listing Run file artifacts resolves `card_ref` and `relative_path` in a
/// constant number of Postgres statements at both 1 and 50 files (zero N+1).
///
/// # Errors
/// Returns any server, client, or assertion failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the serialized Postgres-backed journey lane"]
async fn list_artifacts_resolves_card_refs_in_constant_sql_statements()
-> Result<(), ServerJourneyError> {
    let statements = wyrd_testing::StatementCapture::installed(&["artifacts"]);
    let server = WyrdTestServer::start_bound().await?;
    let client = sdk_client(&server, "exp-artifacts-budget").await?;
    let experiments = Experiments::connect_with(&client).await?;

    let seed_run = |name: &'static str, count: usize| {
        let experiments = &experiments;
        async move {
            let run = experiments
                .start_run(StartRun::builder(name).build()?)
                .await?;
            let run_id = run.run_id().clone();
            for index in 0..count {
                run.log_text(
                    &format!("payload-{index}"),
                    &format!("notes/file-{index:02}.txt"),
                )
                .await?;
            }
            run.end(RunStatus::Finished).await?;
            Ok::<RunId, ServerJourneyError>(run_id)
        }
    };

    let run_one = seed_run("artifacts-budget-1", 1).await?;
    let run_fifty = seed_run("artifacts-budget-50", 50).await?;

    // Wait until both Runs' file artifacts are read-visible in Bifrost.
    artifacts_until(&experiments, &run_one, |items| items.len() == 1).await?;
    artifacts_until(&experiments, &run_fifty, |items| items.len() == 50).await?;

    let query = RunArtifactsQuery {
        limit: Some(100),
        ..Default::default()
    };

    let _ = statements.take();
    let page_one = experiments.list_artifacts(&run_one, &query).await?;
    let stmts_one = statements.take();

    let _ = statements.take();
    let page_fifty = experiments.list_artifacts(&run_fifty, &query).await?;
    let stmts_fifty = statements.take();

    assert_eq!(page_one.items.len(), 1);
    assert_eq!(page_fifty.items.len(), 50);
    for artifact in page_one.items.iter().chain(page_fifty.items.iter()) {
        match artifact {
            RunArtifact::File {
                card_ref,
                relative_path,
                ..
            } => {
                assert!(
                    card_ref.is_some(),
                    "RunArtifact::File must carry resolved card_ref"
                );
                assert!(
                    relative_path.is_some(),
                    "RunArtifact::File must carry resolved relative_path"
                );
            }
            RunArtifact::Table { .. } => return Err("unexpected table artifact".into()),
        }
    }

    assert!(
        !stmts_one.is_empty(),
        "StatementCapture must observe SQL statements inside Tracking::artifacts"
    );
    assert_eq!(
        stmts_one.len(),
        stmts_fifty.len(),
        "Tracking::artifacts SQL statement count must stay constant between 1 ({}) and 50 ({}) files:\n1 file: {stmts_one:#?}\n50 files: {stmts_fifty:#?}",
        stmts_one.len(),
        stmts_fifty.len()
    );
    server.shutdown().await?;
    Ok(())
}
