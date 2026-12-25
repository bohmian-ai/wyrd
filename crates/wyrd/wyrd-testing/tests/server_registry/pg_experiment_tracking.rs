//! Experiment tracking reads and recording against a bound server with real
//! Postgres and Bifrost.
//!
//! A recorded Run is read from Bifrost alone: its reads survive the loss of
//! its write-coordination row, a failed or degraded query is never answered
//! as a page or as a complete recording, and a recording Scribe took only
//! part of is never acknowledged. Runs compare, and their curves, hardware
//! and native tables read, at a statement cost no selection size changes.

use std::sync::Arc;
use std::time::Duration;

use arrow::array::{ArrayRef, Int64Array, StringArray};
use arrow::record_batch::RecordBatch;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use bifrost_oracle::catalog::TableRef;
use bifrost_oracle::limits::IngestLimits;
use bifrost_oracle::namespaces::BifrostNamespace;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use serde_json::{Value, json};
use uuid::Uuid;
use wyrd_client::WyrdClient;
use wyrd_client::auth::AuthMiddleware;
use wyrd_client::cards::{CardRef, Cards};
use wyrd_client::config::ClientConfig;
use wyrd_client::experiments::{
    ExperimentRun, ExperimentSelector, Experiments, Metric, MetricHistoryQuery, Parameter,
    RunArtifactsQuery, RunId, RunQuery, RunRecord, RunStatus, StartRun,
};
use wyrd_client::transport::HttpTransport;
use wyrd_client::transport::config::{GrpcConfig, HttpConfig};
use wyrd_client::transport::credential::ResolvedCredential;
use wyrd_runtime::Permission;
use wyrd_server_bifrost::oracle::set_tail_listing_unavailable_for_table_for_test;
use wyrd_server_registry::experiments::run_recorded_under;
use wyrd_spec::experiment::{
    DescriptionChange, HardwareMeasurement, HardwareRecording, RecordArtifact, RecordRunRequest,
};
use wyrd_spec::metadata::Labels;

use wyrd_testing::principal::within_propagation;
use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer, WyrdTestServerBuilder};

/// How long a read may take to show records the server accepted.
const VISIBLE: Duration = Duration::from_secs(60);

/// The Experiment every trial here belongs to.
const EXPERIMENT: &str = "churn_prediction";

/// Start `builder`'s bound server and connect an administrator's tracking
/// handle to it.
///
/// # Panics
/// Panics when the server, the administrator, or the handle cannot start.
async fn tracking(builder: WyrdTestServerBuilder) -> (WyrdTestServer, Experiments) {
    let (server, client) = connected(builder).await;
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("handle connects");
    (server, experiments)
}

/// Start `builder`'s bound server and build an administrator's client of it.
///
/// # Panics
/// Panics when the server, the administrator, or the client cannot start.
async fn connected(builder: WyrdTestServerBuilder) -> (WyrdTestServer, WyrdClient) {
    let (server, _, client) = Box::pin(authenticated(builder)).await;
    (server, client)
}

/// Start `builder`'s bound server and return it with an administrator's
/// access token and client.
///
/// # Panics
/// Panics when the server, the administrator, or the client cannot start.
async fn authenticated(builder: WyrdTestServerBuilder) -> (WyrdTestServer, String, WyrdClient) {
    let server = Box::pin(builder.start_bound())
        .await
        .expect("bound server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("tracking-admin", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let config = ClientConfig {
        grpc: GrpcConfig {
            endpoint: server.grpc_url().expect("a bound server"),
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: server.base_url().expect("a bound server").to_owned(),
            ..HttpConfig::default()
        },
        ..ClientConfig::default()
    };
    let auth = AuthMiddleware::new(
        &config,
        ResolvedCredential::BearerToken(SecretString::from(jwt.clone())),
    )
    .expect("client auth builds");
    let transport = HttpTransport::new(&config.http, Arc::clone(&auth)).expect("transport builds");
    let client = WyrdClient::from_parts(auth, transport, config.grpc);
    (server, jwt, client)
}

/// Declare the document Artifact a trial names as its output.
///
/// # Panics
/// Panics when the declaration is refused.
async fn weights(client: &WyrdClient) -> CardRef {
    let tree = tempfile::tempdir().expect("a declaration directory");
    std::fs::write(tree.path().join("weights.txt"), b"0.25").expect("the weights write");
    let card = tree.path().join("weights.yaml");
    std::fs::write(
        &card,
        "apiVersion: wyrd/v1\nkind: Artifact\nmetadata:\n  name: churn-weights\nartifacts:\n  - relative_path: weights.txt\n    content_type: text/plain\nspec:\n  \
         artifact_kind: document\n  content_type: text/plain\n",
    )
    .expect("the declaration writes");
    Cards::connect_with(client)
        .await
        .expect("handle connects")
        .declare_from_path(&card)
        .await
        .expect("an Artifact declares")
        .root
}

/// Start one trial named `run_name`.
///
/// # Panics
/// Panics when the start is refused.
async fn trial(experiments: &Experiments, run_name: &str) -> ExperimentRun {
    let start = StartRun::builder(EXPERIMENT)
        .run_name(run_name)
        .build()
        .expect("the start is valid");
    experiments.start_run(start).await.expect("the Run starts")
}

/// Record and finish one trial with a parameter, two samples and a named
/// output, and return it once its recording reads complete.
///
/// # Panics
/// Panics when a record is refused or the recording never reads complete.
async fn finished(experiments: &Experiments, weights: CardRef) -> RunRecord {
    let run = trial(experiments, "depth-8").await;
    let run_id = run.run_id().clone();
    run.log_parameter(Parameter::new("max_depth", 8_i64).expect("valid"))
        .expect("the parameter queues");
    for (step, value) in [(1, 0.81), (2, 0.91)] {
        run.log_metric(
            Metric::new("auc", value)
                .and_then(|metric| metric.with_step(step))
                .expect("valid"),
        )
        .expect("the sample queues");
    }
    run.log_artifact(weights, Some("weights/final"))
        .await
        .expect("the output queues");
    run.end(RunStatus::Finished).await.expect("the Run ends");
    complete(experiments, &run_id).await
}

/// Read `run_id` until it is visible in Bifrost.
///
/// # Panics
/// Panics when a read fails or the Run is not visible within [`VISIBLE`].
async fn complete(experiments: &Experiments, run_id: &RunId) -> RunRecord {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let record = experiments.get_run(run_id).await;
        if let Ok(record) = &record
            && record.summary.status == RunStatus::Finished
        {
            return record.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Run {run_id} never read complete: {record:?}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The search for this Experiment's Runs.
fn complete_only() -> RunQuery {
    RunQuery {
        experiment: Some(ExperimentSelector::Name(
            EXPERIMENT.parse().expect("a Card name"),
        )),
        ..RunQuery::default()
    }
}

/// A complete Run's search result, record, metric history and named outputs
/// are the same after its write-coordination row is gone, while a write to
/// it no longer finds it: nothing a read answers comes from that row.
///
/// # Panics
/// Panics when a read changes or fails once the row is removed.
#[tokio::test(flavor = "multi_thread")]
async fn recorded_reads_survive_a_missing_coordination_row() {
    let (server, client) = connected(WyrdTestServer::builder()).await;
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("handle connects");
    let record = finished(&experiments, weights(&client).await).await;
    let run_id = record.summary.run_id.clone();
    let history = MetricHistoryQuery::default();
    let outputs = RunArtifactsQuery::default();
    let found = experiments
        .search_runs(&complete_only())
        .await
        .expect("the search reads");
    let points = experiments
        .get_metric_history(&run_id, "auc", &history)
        .await
        .expect("the history reads");
    let artifacts = experiments
        .list_artifacts(&run_id, &outputs)
        .await
        .expect("the outputs read");
    assert_eq!(found.items.len(), 1);
    assert_eq!(points.items.len(), 2);
    assert_eq!(artifacts.items.len(), 1);

    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    let removed = sqlx::query("DELETE FROM wyrd.experiment_runs WHERE run_id = $1::uuid")
        .bind(run_id.to_string())
        .execute(&mut **conn.transaction())
        .await
        .expect("the coordination row deletes");
    assert_eq!(removed.rows_affected(), 1);
    conn.commit().await.expect("the deletion commits");

    let gone = experiments
        .resume(&run_id)
        .await
        .expect_err("write coordination no longer knows the Run");
    assert_eq!(gone.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");
    assert_eq!(
        experiments.get_run(&run_id).await.expect("the Run reads"),
        record
    );
    assert_eq!(
        experiments
            .search_runs(&complete_only())
            .await
            .expect("the search reads"),
        found
    );
    assert_eq!(
        experiments
            .get_metric_history(&run_id, "auc", &history)
            .await
            .expect("the history reads"),
        points
    );
    assert_eq!(
        experiments
            .list_artifacts(&run_id, &outputs)
            .await
            .expect("the outputs read"),
        artifacts
    );
}

/// A query that fails after its schema or after a result batch fails the
/// read: no search page and no Run is answered from what arrived. A query
/// that ran without its live source answers no complete recording: the Run
/// reads pending and a search for complete recordings is refused. Each read
/// answers in full again once its query does.
///
/// # Panics
/// Panics when a failed query answers, or a degraded one certifies a
/// recording complete.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_or_degraded_query_answers_nothing_complete() {
    let (server, jwt, client) = authenticated(WyrdTestServer::builder()).await;
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("handle connects");
    let record = finished(&experiments, weights(&client).await).await;
    let run_id = record.summary.run_id.clone();

    server.fail_next_query_after_schema();
    let page = experiments.search_runs(&complete_only()).await;
    assert!(page.is_err(), "a failed search answered {page:?}");
    // Sent once: the client would repeat an idempotent read, and the fault
    // fails one query.
    server.fail_next_query_after_batch();
    let read = server
        .oneshot_authenticated(
            &jwt,
            Request::get(format!(
                "/v1/tenants/test-tenant-1/experiments/runs/{run_id}"
            ))
            .body(Body::empty())
            .expect("a request"),
        )
        .await
        .expect("route responds");
    assert_eq!(
        read.status(),
        StatusCode::BAD_GATEWAY,
        "a failed read answers no Run"
    );

    // Unpublished, the Run is held by the live source alone: a query without
    // that source cannot say the Run does not exist.
    server.set_tail_discovery_unavailable_for_test(true);
    let hidden = experiments.get_run(&run_id).await;
    server.set_tail_discovery_unavailable_for_test(false);
    assert_eq!(
        hidden
            .expect_err("a degraded query does not know the Run")
            .code(),
        "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"
    );

    // Published, a degraded read with live tail unavailable returns an error.
    server.flush_bifrost().await.expect("Bifrost flushes");
    server.set_tail_discovery_unavailable_for_test(true);
    let degraded = experiments.get_run(&run_id).await;
    let refused = experiments.search_runs(&complete_only()).await;
    server.set_tail_discovery_unavailable_for_test(false);
    assert_eq!(
        degraded.expect_err("a degraded read fails").code(),
        "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"
    );
    assert_eq!(
        refused
            .expect_err("a degraded query selects no complete recording")
            .code(),
        "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"
    );

    assert_eq!(
        experiments.get_run(&run_id).await.expect("the Run reads"),
        record
    );
    let found = experiments
        .search_runs(&complete_only())
        .await
        .expect("the search reads");
    assert_eq!(found.items.len(), 1);
}

/// Oracle refuses a history read whose authority lacks the tracking tables:
/// the reader answers the refusal, never "no such Run", and one denied
/// decision is retained. The same read under the tracking tables' grant finds
/// the Run.
///
/// # Panics
/// Panics when the ungranted read answers, its denial is not recorded exactly
/// once, or the granted read misses the Run.
#[tokio::test(flavor = "multi_thread")]
async fn an_ungranted_history_read_is_refused_and_recorded_once() {
    let (server, client) = connected(WyrdTestServer::builder()).await;
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("handle connects");
    let record = finished(&experiments, weights(&client).await).await;
    let run =
        uuid::Uuid::parse_str(&record.summary.run_id.to_string()).expect("a Run id is a UUID");
    let tenant = server.data_tenant_id();
    let state = server.state().registry();

    let (ungranted, authority) = server
        .system_read_authority_for_test(
            tenant,
            &[TableRef::new(BifrostNamespace::Storage, "objects")],
        )
        .await
        .expect("an authority without the tracking tables resolves");
    let refused = run_recorded_under(state, authority, run)
        .await
        .expect_err("an ungranted history read is refused");
    assert_eq!(refused.code(), "WYRD_VALA_403_QUERY_FORBIDDEN", "{refused}");
    assert_eq!(
        server
            .retained_decisions_by(tenant, ungranted)
            .await
            .expect("decisions read"),
        [["vala.query.sync", "bifrost_query:read", "denied"].map(|text| Some(text.to_owned()))]
    );

    let tables =
        ["runs", "run_cards"].map(|name| TableRef::new(BifrostNamespace::Experiments, name));
    let (_, authority) = server
        .system_read_authority_for_test(tenant, &tables)
        .await
        .expect("the history authority resolves");
    assert!(
        run_recorded_under(state, authority, run)
            .await
            .expect("a granted history read answers"),
        "the recorded Run reads"
    );
}

/// A read whose completeness query ran with every source, but one of whose
/// later queries ran without its live source, answers no complete recording:
/// the Run, its metric history and its named outputs read pending, a search
/// for complete recordings is refused, and a search that includes pending
/// Runs answers them pending. Each read answers complete again once its
/// queries run with every source.
///
/// # Panics
/// Panics when a response certifies a recording complete although one of its
/// queries was degraded.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_degraded_read_answers_nothing_complete() {
    let (server, client) = connected(WyrdTestServer::builder()).await;
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("handle connects");
    let record = finished(&experiments, weights(&client).await).await;
    let run_id = record.summary.run_id.clone();
    server.flush_bifrost().await.expect("Bifrost flushes");
    let with_pending = complete_only();

    // Each read that encounters a degraded tail listing fails with
    // WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE rather than returning partial
    // results. Once the outage ends, each read succeeds again.
    let degraded = |table: &'static str, listed: usize| {
        set_tail_listing_unavailable_for_table_for_test(Some((table, listed)));
    };
    degraded("metrics", 0);
    let read = experiments.get_run(&run_id).await;
    degraded("metrics", 0);
    let refused = experiments.search_runs(&complete_only()).await;
    degraded("metrics", 0);
    let history = experiments
        .get_metric_history(&run_id, "auc", &MetricHistoryQuery::default())
        .await;
    degraded("artifacts", 0);
    let outputs = experiments
        .list_artifacts(&run_id, &RunArtifactsQuery::default())
        .await;
    set_tail_listing_unavailable_for_table_for_test(None);

    assert_eq!(
        read.expect_err("a degraded read fails").code(),
        "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"
    );
    assert_eq!(
        refused.expect_err("a degraded query refuses").code(),
        "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"
    );
    assert_eq!(
        history.expect_err("a degraded history fails").code(),
        "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"
    );
    assert_eq!(
        outputs.expect_err("degraded outputs fail").code(),
        "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"
    );

    assert_eq!(
        experiments.get_run(&run_id).await.expect("the Run reads"),
        record
    );
    let found = experiments
        .search_runs(&with_pending)
        .await
        .expect("the search reads");
    assert_eq!(found.items.len(), 1);
}

/// Largest ingest request the partial-rejection server's Scribe takes.
const SMALL_REQUEST_BYTES: usize = 64 * 1024;

/// A recording Scribe takes only part of is not acknowledged: its small
/// parameters fit a request and one parameter never can, so the handle's
/// `end` fails instead of reporting a Run whose recording can never read
/// complete.
///
/// # Panics
/// Panics when the Run ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_partially_rejected_recording_does_not_end_the_run() {
    let limits = IngestLimits {
        max_frame_bytes: SMALL_REQUEST_BYTES,
        ..IngestLimits::default()
    };
    let (_server, experiments) = Box::pin(tracking(
        WyrdTestServer::builder().with_scribe_ingest_limits_for_test(limits),
    ))
    .await;
    let run = trial(&experiments, "oversized").await;
    let run_id = run.run_id().clone();
    run.log_parameters(&[
        Parameter::new("max_depth", 8_i64).expect("valid"),
        Parameter::new("rate", 0.25_f64).expect("valid"),
        Parameter::new("vocabulary", "x".repeat(2 * SMALL_REQUEST_BYTES)).expect("valid"),
        Parameter::new("booster", "gbtree").expect("valid"),
    ])
    .expect("the parameters queue");

    let refused = run
        .end(RunStatus::Finished)
        .await
        .expect_err("a recording missing a parameter is not accepted");
    assert_eq!(refused.code(), "WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE");
    let read = experiments.get_run(&run_id).await.expect("the Run reads");
    assert_eq!(read.summary.status, RunStatus::Running);
}

/// One page of `run_id`'s stored output files for the query string `query`.
///
/// # Panics
/// Panics when the route does not answer or its body is not JSON.
async fn files(
    server: &WyrdTestServer,
    jwt: &str,
    run_id: &RunId,
    query: &str,
) -> (StatusCode, serde_json::Value) {
    let response = server
        .oneshot_authenticated(
            jwt,
            Request::get(format!(
                "/v1/tenants/test-tenant-1/experiments/runs/{run_id}/files?{query}"
            ))
            .body(Body::empty())
            .expect("a request"),
        )
        .await
        .expect("route responds");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("the body reads");
    (
        status,
        serde_json::from_slice(&body).expect("the body is JSON"),
    )
}

/// The Run-relative paths of one files page.
fn paths(page: &serde_json::Value) -> Vec<&str> {
    page["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|file| file["path"].as_str().expect("a path"))
        .collect()
}

/// A Run's file listing is the completed objects of its current Artifact
/// outputs, read from the object inventory: a single file is named by its
/// output path and a directory's files under it, a republished path lists
/// only its current snapshot, search, path prefix and content-type prefix
/// select before paging, every
/// page continues the same listing without loss or repeat, a cursor never
/// continues another listing, and a deleted Artifact lists nothing.
///
/// # Panics
/// Panics when a listing differs from the files the trial published.
#[tokio::test(flavor = "multi_thread")]
async fn run_files_list_current_completed_outputs_in_path_order() {
    let (server, jwt, client) = authenticated(WyrdTestServer::builder()).await;
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("handle connects");
    let run = trial(&experiments, "files").await;
    let run_id = run.run_id().clone();
    let plots = tempfile::tempdir().expect("a plot directory");
    std::fs::create_dir(plots.path().join("roc")).expect("a nested directory");
    for (path, bytes) in [("loss.png", b"loss"), ("roc/auc.png", b"auc!")] {
        std::fs::write(plots.path().join(path), bytes).expect("a plot writes");
    }
    run.log_artifact(plots.path().to_path_buf(), Some("plots"))
        .await
        .expect("the directory publishes");
    run.log_text("draft", "notes/summary.txt")
        .await
        .expect("the first notes publish");
    let notes = run
        .log_text("final", "notes/summary.txt")
        .await
        .expect("the current notes publish");
    let config = run
        .log_json(&serde_json::json!({"depth": 8}), "config.json")
        .await
        .expect("the config publishes");
    run.end(RunStatus::Finished).await.expect("the Run ends");
    complete(&experiments, &run_id).await;

    let deadline = tokio::time::Instant::now() + VISIBLE;
    let all = loop {
        let (status, page) = files(&server, &jwt, &run_id, "").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        if paths(&page)
            == [
                "config.json",
                "notes/summary.txt",
                "plots/loss.png",
                "plots/roc/auc.png",
            ]
            && page["items"][1]["artifact"]["uid"] == notes.uid.as_ref().expect("a uid").as_str()
        {
            break page;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "finished Run still missing current outputs: {page}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let summary = &all["items"][1];
    assert_eq!(summary["output_path"], "notes/summary.txt");
    assert_eq!(summary["relative_path"], "summary.txt");
    assert_eq!(
        summary["artifact"]["uid"],
        notes.uid.as_ref().expect("a uid").as_str()
    );
    assert_eq!(summary["size_bytes"], 5);
    assert_eq!(
        summary["sha256"],
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"final"))
    );
    assert_eq!(all["items"][3]["relative_path"], "roc/auc.png");

    let (_, searched) = files(&server, &jwt, &run_id, "search=AUC").await;
    assert_eq!(paths(&searched), ["plots/roc/auc.png"]);
    let (_, prefixed) = files(&server, &jwt, &run_id, "prefix=plots/").await;
    assert_eq!(paths(&prefixed), ["plots/loss.png", "plots/roc/auc.png"]);
    let (_, images) = files(&server, &jwt, &run_id, "content_type=image/").await;
    assert_eq!(paths(&images), ["plots/loss.png", "plots/roc/auc.png"]);
    let (_, texts) = files(&server, &jwt, &run_id, "content_type=text/plain").await;
    assert_eq!(paths(&texts), ["notes/summary.txt"]);

    let mut walked = Vec::new();
    let mut query = "limit=1".to_owned();
    loop {
        let (status, page) = files(&server, &jwt, &run_id, &query).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(paths(&page).len(), 1, "{page}");
        walked.extend(paths(&page).into_iter().map(str::to_owned));
        let Some(next) = page["next_cursor"].as_str() else {
            break;
        };
        query = format!("limit=1&cursor={next}");
    }
    assert_eq!(walked, paths(&all));

    let (_, first) = files(&server, &jwt, &run_id, "limit=1&search=png").await;
    let cursor = first["next_cursor"].as_str().expect("a second page");
    let (status, refused) = files(&server, &jwt, &run_id, &format!("cursor={cursor}")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "WYRD_EXPERIMENT_422_INVALID_INPUT");

    Cards::connect_with(&client)
        .await
        .expect("handle connects")
        .delete(wyrd_client::cards::CardSelector::Exact(config))
        .await
        .expect("the config deletes");
    let (_, remaining) = files(&server, &jwt, &run_id, "").await;
    assert_eq!(
        paths(&remaining),
        ["notes/summary.txt", "plots/loss.png", "plots/roc/auc.png"]
    );
    assert!(all["next_cursor"].is_null());
}

/// The preview `jwt` reads of `selection` of `file`, a Run files listing
/// item.
///
/// # Panics
/// Panics when the route does not answer or its body is not JSON.
async fn preview(
    server: &WyrdTestServer,
    jwt: &str,
    file: &serde_json::Value,
    selection: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let body = serde_json::json!({
        "card_uid": file["artifact"]["uid"],
        "relative_path": file["relative_path"],
        "selection": selection,
    });
    let response = server
        .oneshot_authenticated(
            jwt,
            Request::post("/v1/tenants/test-tenant-1/cards/preview")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("a request"),
        )
        .await
        .expect("route responds");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 22)
        .await
        .expect("the body reads");
    (
        status,
        serde_json::from_slice(&body).expect("the body is JSON"),
    )
}

/// A browser preview reads a Run's published files through the Agent
/// reader: an image returns its pixels, a CSV table a bounded page that its
/// cursor continues, text its lines, and a format the reader cannot serve
/// no content with its limitation. A caller without the Card read, or in
/// another tenant, reads nothing, and a deleted Artifact's file is gone.
///
/// # Panics
/// Panics when a preview differs from the published bytes or a refused
/// caller reads content.
#[tokio::test(flavor = "multi_thread")]
async fn previews_read_published_files_through_the_artifact_reader() {
    let (server, jwt, client) = authenticated(WyrdTestServer::builder()).await;
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("handle connects");
    let run = trial(&experiments, "previews").await;
    let run_id = run.run_id().clone();
    let pixel = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
    )
    .expect("the pixel decodes");
    run.log_plot(&pixel, "plots/pixel.png")
        .await
        .expect("the plot publishes");
    run.log_text("alpha\nbeta\n", "notes.txt")
        .await
        .expect("the notes publish");
    let tree = tempfile::tempdir().expect("a source directory");
    let mut table = b"step,auc\n".to_vec();
    for step in 1..=3 {
        table.extend_from_slice(format!("{step},0.{step}\n").as_bytes());
    }
    std::fs::write(tree.path().join("table.csv"), &table).expect("the table writes");
    std::fs::write(tree.path().join("weights.bin"), [0_u8, 159, 146, 150]).expect("weights write");
    run.log_artifact(tree.path().join("table.csv"), None)
        .await
        .expect("the table publishes");
    let weights = run
        .log_artifact(tree.path().join("weights.bin"), None)
        .await
        .expect("the weights publish");
    run.end(RunStatus::Finished).await.expect("the Run ends");
    complete(&experiments, &run_id).await;
    let (_, listed) = files(&server, &jwt, &run_id, "").await;
    let file = |path: &str| {
        listed["items"]
            .as_array()
            .expect("items")
            .iter()
            .find(|file| file["path"] == path)
            .cloned()
            .unwrap_or_else(|| panic!("{path} is listed: {listed}"))
    };

    let (status, image) = preview(&server, &jwt, &file("plots/pixel.png"), "auto".into()).await;
    assert_eq!(status, StatusCode::OK, "{image}");
    assert_eq!(image["content"]["image"]["width"], 1);
    assert_eq!(image["media"]["mime_type"], "image/png");
    assert_eq!(
        base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            image["media"]["data"].as_str().expect("image data")
        )
        .expect("the media decodes"),
        pixel
    );
    assert_eq!(image["size_bytes"], pixel.len());

    let first = serde_json::json!({"table": {"limit": 2}});
    let (_, rows) = preview(&server, &jwt, &file("table.csv"), first).await;
    assert_eq!(
        rows["content"]["table"]["columns"],
        serde_json::json!(["step", "auc"])
    );
    assert_eq!(
        rows["content"]["table"]["rows"][1]["cells"],
        serde_json::json!(["2", "0.2"])
    );
    let next = serde_json::json!({"table": {"cursor": rows["next_cursor"]}});
    let (_, rest) = preview(&server, &jwt, &file("table.csv"), next).await;
    assert_eq!(rest["content"]["table"]["rows"][0]["row"], 4);
    assert_eq!(rest["next_cursor"], serde_json::Value::Null);

    let (_, text) = preview(&server, &jwt, &file("notes.txt"), "auto".into()).await;
    let lines: Vec<&str> = text["content"]["text"]["units"]
        .as_array()
        .expect("units")
        .iter()
        .map(|unit| unit["text"].as_str().expect("text"))
        .collect();
    assert_eq!(lines, ["alpha", "beta"]);

    let (status, opaque) = preview(&server, &jwt, &file("weights.bin"), "auto".into()).await;
    assert_eq!(status, StatusCode::OK, "{opaque}");
    assert_eq!(opaque["content"], serde_json::Value::Null);
    assert_eq!(
        opaque["limitations"].as_array().map(Vec::len),
        Some(1),
        "{opaque}"
    );

    let Bootstrap::User { jwt: bare, .. } = server
        .bootstrap_user("tracking-bare", &[])
        .await
        .expect("a bare user bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let (status, denied) = preview(&server, &bare, &file("notes.txt"), "auto".into()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
    let other = server
        .seed_tenant("tracking-other")
        .await
        .expect("another tenant seeds");
    let Bootstrap::User { jwt: foreign, .. } = server
        .bootstrap_user_in_tenant(other, "tracking-foreign", &["admin"])
        .await
        .expect("a foreign admin bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let (status, hidden) = preview(&server, &foreign, &file("notes.txt"), "auto".into()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{hidden}");
    assert_eq!(hidden.get("content"), None);

    Cards::connect_with(&client)
        .await
        .expect("handle connects")
        .delete(wyrd_client::cards::CardSelector::Exact(weights))
        .await
        .expect("the weights delete");
    let (status, gone) = preview(&server, &jwt, &file("weights.bin"), "auto".into()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{gone}");
}

/// An observed zero and an unrecorded series remain distinguishable after termination.
///
/// # Panics
/// Panics if either history loses its meaning or the recorded point never appears.
#[tokio::test]
async fn console_zero_is_not_missing() {
    let (server, experiments) = Box::pin(tracking(WyrdTestServer::builder())).await;
    let run = trial(&experiments, "zero").await;
    let id = run.run_id().clone();
    run.log_metric(Metric::new("loss", 0.0).expect("zero metric"))
        .expect("queued");
    run.end(RunStatus::Finished).await.expect("finished");
    complete(&experiments, &id).await;
    let query = MetricHistoryQuery::default();
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let history = experiments
            .get_metric_history(&id, "loss", &query)
            .await
            .expect("recorded history");
        if !history.items.is_empty() {
            assert_eq!(history.items.len(), 1);
            assert_eq!(history.items[0].value, 0.0);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "zero point never visible"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let absent = experiments
        .get_metric_history(&id, "never-recorded", &query)
        .await
        .expect("absent history");
    assert!(absent.items.is_empty());
    server.shutdown().await.expect("server shuts down");
}

/// Handler spans whose statements the read journey counts.
const READS: &[&str] = &[
    "compare_runs_http",
    "metric_histories_http",
    "run_hardware_http",
    "run_tables_http",
    "run_table_preview_http",
    "run_files_http",
];

/// The instant `second` seconds into every fixture recording.
///
/// # Panics
/// Panics when the instant is out of range.
fn at(second: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + second, 0).expect("an instant")
}

/// A batch that records nothing yet, under its own idempotency key.
fn batch() -> RecordRunRequest {
    RecordRunRequest {
        idempotency_key: Uuid::now_v7(),
        metrics: Vec::new(),
        parameters: Vec::new(),
        labels: Labels::new(),
        description: DescriptionChange::Keep,
        cards: Vec::new(),
        artifacts: Vec::new(),
        hardware: None,
        hardware_measurements: Vec::new(),
    }
}

/// `count` samples of `metric`, the value of each its step, from step zero.
///
/// # Panics
/// Panics when a sample is invalid.
fn samples(metric: &str, count: i64) -> Vec<Metric> {
    (0..count)
        .map(|step| {
            let value = f64::from(i32::try_from(step).expect("a small step"));
            Metric::new(metric, value)
                .and_then(|sample| sample.with_step(step))
                .expect("a valid sample")
                .with_timestamp(at(step))
        })
        .collect()
}

/// An output table of `rows` rows labelled `{prefix}-{index}`.
///
/// # Panics
/// Panics when the batch cannot be built.
fn labelled(prefix: &str, rows: i64) -> RecordBatch {
    let labels: ArrayRef = Arc::new(StringArray::from_iter_values(
        (0..rows).map(|row| format!("{prefix}-{row}")),
    ));
    let scores: ArrayRef = Arc::new(Int64Array::from_iter_values(0..rows));
    RecordBatch::try_from_iter([("label", labels), ("score", scores)]).expect("a batch")
}

/// The answer to `body` posted to the tracking route `path` of the workspace
/// `tenant` as `jwt`.
///
/// # Panics
/// Panics when the route does not answer or its body is not JSON.
async fn post(
    server: &WyrdTestServer,
    (tenant, jwt): (&str, &str),
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = server
        .oneshot_authenticated(
            jwt,
            Request::post(format!("/v1/tenants/{tenant}/experiments/runs/{path}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("a request"),
        )
        .await
        .expect("route responds");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 4 << 20)
        .await
        .expect("the body reads");
    (
        status,
        serde_json::from_slice(&body).expect("the body is JSON"),
    )
}

/// The access token of a new user holding `roles`.
///
/// # Panics
/// Panics when the user cannot be bootstrapped.
async fn reader(server: &WyrdTestServer, name: &str, roles: &[&str]) -> String {
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user(name, roles)
        .await
        .expect("a reader bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    jwt
}

/// Runs compare in the order they are named, each with its own metrics,
/// parameters, Cards and hardware state; several curves and one Run's
/// hardware page without loss or repeat; and a path shows the output it
/// currently holds, whatever its kind. The Bifrost statements each read
/// costs are the same for one item and for a full page, and none asks the
/// Run's write-coordination row, so every answer outlives it. A caller
/// without the Run, without the table, or of another workspace is told
/// nothing a Run recorded.
///
/// # Panics
/// Panics when an answer, its cost, or a refusal differs.
#[tokio::test(flavor = "multi_thread")]
async fn runs_compare_and_show_current_outputs_at_a_fixed_cost() {
    let capture = StatementCapture::installed(READS);
    let (server, jwt, client) = authenticated(WyrdTestServer::builder()).await;
    let admin = ("test-tenant-1", jwt.as_str());
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("handle connects");
    let model = weights(&client).await;

    // `wide` holds what fills every page; `bare` a measured zero and no hardware.
    let wide = trial(&experiments, "wide").await;
    let wide_id = wide.run_id().clone();
    wide.log_parameter(Parameter::new("seed", 9_007_199_254_740_993_i64).expect("valid"))
        .expect("the parameter queues");
    let predictions = wide
        .log_table("predictions", &labelled("wide", 60), None)
        .await
        .expect("a table logs");
    wide.log_table("audit", &labelled("none", 0), None)
        .await
        .expect("an empty table logs");
    wide.log_table("swap", &labelled("swap", 2), None)
        .await
        .expect("a table logs");
    let mut metrics = samples("loss", 250);
    metrics.extend((0..11).flat_map(|index| samples(&format!("curve-{index:02}"), 3)));
    experiments
        .record(
            &wide_id,
            &RecordRunRequest {
                metrics,
                cards: vec![model.clone()],
                hardware: Some(HardwareRecording {
                    enabled: true,
                    ..HardwareRecording::default()
                }),
                ..batch()
            },
        )
        .await
        .expect("the metrics record");
    // Two series share every instant, so only sequence and ordinal order them.
    for part in 0..3 {
        let hardware_measurements = (0..700)
            .map(|index| HardwareMeasurement {
                name: ["cpu.utilization", "memory.used"][index % 2].to_owned(),
                value: 0.0,
                observed_at: at(part * 350 + i64::try_from(index / 2).expect("small")),
            })
            .collect();
        experiments
            .record(
                &wide_id,
                &RecordRunRequest {
                    hardware_measurements,
                    ..batch()
                },
            )
            .await
            .expect("the hardware records");
    }
    let bare = trial(&experiments, "bare").await;
    let bare_id = bare.run_id().clone();
    bare.log_table("predictions", &labelled("bare", 3), None)
        .await
        .expect("the same table takes another Run");
    experiments
        .record(
            &bare_id,
            &RecordRunRequest {
                metrics: samples("loss", 1),
                ..batch()
            },
        )
        .await
        .expect("the zero records");
    let other = StartRun::builder("another_experiment")
        .run_name("outside")
        .build()
        .expect("the start is valid");
    let other = experiments.start_run(other).await.expect("the Run starts");
    let other_id = other.run_id().clone();
    for run in [wide, bare, other] {
        run.end(RunStatus::Finished).await.expect("the Run ends");
    }
    for run_id in [&wide_id, &bare_id, &other_id] {
        complete(&experiments, run_id).await;
    }
    server.flush_bifrost().await.expect("Bifrost flushes");
    let wide_run = experiments.get_run(&wide_id).await.expect("the Run reads");
    let bare_run = experiments.get_run(&bare_id).await.expect("the Run reads");
    let experiment_uid = wide_run.summary.experiment_ref.uid.clone().expect("a UID");

    let measured = async |path: String, body: Value| {
        let _ = (capture.take_submissions(), capture.take());
        let (status, answer) = post(&server, admin, &path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        let coordination = capture.take_touching(&["experiment_runs"]);
        assert!(coordination.is_empty(), "{path}: {coordination:?}");
        (answer, capture.take_submissions())
    };
    let compare = |ids: &[&RunId]| json!({"experiment_uid": experiment_uid, "run_ids": ids});

    // The order asked for, and a Run of another Experiment is no Run of this one.
    let (compared, cost) = measured("compare".into(), compare(&[&bare_id, &wide_id])).await;
    assert_eq!(cost, 5);
    assert_eq!(
        compared["runs"],
        json!([{"run": bare_run}, {"run": wide_run}])
    );
    assert_eq!(compared["runs"][0]["run"]["metrics"][0]["value"], 0.0);
    assert_eq!(compared["runs"][0]["run"]["hardware"]["enabled"], false);
    assert_eq!(
        compared["runs"][1]["run"]["parameters"]["seed"]["value"],
        9_007_199_254_740_993_i64
    );
    let (compared, cost) =
        measured("compare".into(), compare(&[&wide_id, &other_id, &bare_id])).await;
    assert_eq!(cost, 5);
    assert_eq!(compared["runs"][0]["run"]["run_id"], json!(wide_id));
    assert_eq!(
        compared["runs"][1]["problem"]["code"],
        "WYRD_EXPERIMENT_404_RUN_NOT_FOUND"
    );
    assert_eq!(compared["runs"][2]["run"]["run_id"], json!(bare_id));
    let (status, twice) = post(&server, admin, "compare", compare(&[&bare_id, &bare_id])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{twice}");

    // One curve and twelve cost the same; each pages alone and keeps its place.
    let curves = |series: Vec<Value>| json!({"series": series, "order": "step"});
    let loss =
        |cursor: Option<&Value>| json!({"run_id": wide_id, "name": "loss", "cursor": cursor});
    let (one, cost) = measured("metric-histories".into(), curves(vec![loss(None)])).await;
    assert_eq!(cost, 2);
    let mut twelve = vec![json!({"run_id": bare_id, "name": "loss"}), loss(None)];
    twelve.extend(
        (0..8).map(|index| json!({"run_id": wide_id, "name": format!("curve-{index:02}")})),
    );
    twelve.push(json!({"run_id": wide_id, "name": "never-recorded"}));
    twelve.push(json!({"run_id": Uuid::now_v7(), "name": "loss"}));
    let (many, cost) = measured("metric-histories".into(), curves(twelve)).await;
    assert_eq!(cost, 2);
    let steps = |outcome: &Value| -> Vec<i64> {
        outcome["page"]["points"]
            .as_array()
            .expect("points")
            .iter()
            .map(|point| point["step"].as_i64().expect("a step"))
            .collect()
    };
    assert_eq!(many["series"][0]["page"]["points"][0]["value"], 0.0);
    assert_eq!(many["series"][0]["page"]["points"][0]["name"], "loss");
    assert_eq!(steps(&many["series"][0]), [0]);
    assert_eq!(many["series"][1], one["series"][0]);
    assert_eq!(steps(&many["series"][1]), (0..200).collect::<Vec<_>>());
    for index in 0..8 {
        let curve = &many["series"][index + 2];
        assert_eq!(steps(curve), [0, 1, 2]);
        assert_eq!(
            curve["page"]["points"][0]["name"],
            format!("curve-{index:02}")
        );
        assert_eq!(curve["page"].get("next_cursor"), None);
    }
    assert_eq!(many["series"][10], json!({"page": {"points": []}}));
    assert_eq!(
        many["series"][11]["problem"]["code"],
        "WYRD_EXPERIMENT_404_RUN_NOT_FOUND"
    );
    let next = &one["series"][0]["page"]["next_cursor"];
    let foreign = json!({"run_id": bare_id, "name": "loss", "cursor": next});
    let (rest, cost) = measured(
        "metric-histories".into(),
        curves(vec![foreign, loss(Some(next))]),
    )
    .await;
    assert_eq!(cost, 2);
    assert_eq!(
        rest["series"][0]["problem"]["code"],
        "WYRD_EXPERIMENT_422_INVALID_INPUT"
    );
    assert_eq!(steps(&rest["series"][1]), (200..250).collect::<Vec<_>>());
    let single = MetricHistoryQuery {
        order: Some(wyrd_spec::experiment::MetricHistoryOrder::Step),
        cursor: next.as_str().map(str::to_owned),
        limit: Some(200),
        ..MetricHistoryQuery::default()
    };
    let single = experiments
        .get_metric_history(&wide_id, "loss", &single)
        .await
        .expect("a batch's cursor continues the single read");
    assert_eq!(json!(single.items), rest["series"][1]["page"]["points"]);

    // Every hardware sample once, in time, sequence and ordinal order.
    let hardware = format!("{wide_id}/hardware");
    let (first, cost) = measured(hardware.clone(), json!({})).await;
    assert_eq!(cost, 2);
    let (second, cost) = measured(hardware.clone(), json!({"cursor": first["next_cursor"]})).await;
    assert_eq!(cost, 2);
    let mut walked: Vec<_> = [&first, &second]
        .iter()
        .flat_map(|page| page["items"].as_array().expect("samples"))
        .map(|sample| {
            let observed: DateTime<Utc> =
                serde_json::from_value(sample["observed_at"].clone()).expect("an instant");
            (
                observed,
                sample["run_sequence"].as_i64().expect("a sequence"),
                sample["record_ordinal"].as_i64().expect("an ordinal"),
            )
        })
        .collect();
    assert_eq!(first["items"].as_array().map(Vec::len), Some(2_000));
    assert_eq!(walked.len(), 2_100);
    assert_eq!(second.get("next_cursor"), None);
    assert!(walked.is_sorted(), "samples arrive in order");
    walked.dedup();
    assert_eq!(walked.len(), 2_100, "no sample repeats");
    let (none, cost) = measured(format!("{bare_id}/hardware"), json!({})).await;
    assert_eq!((none, cost), (json!({"items": []}), 1), "nothing recorded");
    let (status, moved) = post(
        &server,
        admin,
        &format!("{bare_id}/hardware"),
        json!({"cursor": first["next_cursor"]}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{moved}");

    // Native tables list by path with the identity each path holds.
    let tables = format!("{wide_id}/tables");
    let (listed, cost) = measured(tables.clone(), json!({})).await;
    assert_eq!(cost, 2);
    assert_eq!(paths(&listed), ["audit", "predictions", "swap"]);
    let swapped = listed["items"][2]["table_uid"].clone();
    let audit = listed["items"][0]["table_uid"].clone();
    let bound = listed["items"][1]["table_uid"].clone();
    assert_eq!(bound, json!(predictions.table_uid));

    // Another Run fills a page of tables, and a file takes the path of one.
    let next_run = trial(&experiments, "outputs").await;
    let next_id = next_run.run_id().clone();
    next_run
        .log_table("swap", &labelled("swapped", 2), None)
        .await
        .expect("a table logs");
    let table = |path: String| RecordArtifact::Table {
        path,
        table_uid: predictions.table_uid.clone(),
        table_name: predictions.table_name.clone(),
    };
    experiments
        .record(
            &next_id,
            &RecordRunRequest {
                artifacts: (0..51)
                    .map(|index| table(format!("t_{index:02}")))
                    .collect(),
                ..batch()
            },
        )
        .await
        .expect("the references record");
    next_run
        .log_text("now a file", "swap")
        .await
        .expect("a file takes the path");
    next_run
        .end(RunStatus::Finished)
        .await
        .expect("the Run ends");
    complete(&experiments, &next_id).await;
    server.flush_bifrost().await.expect("Bifrost flushes");
    let replaced = format!("{next_id}/tables");
    let (full, cost) = measured(replaced.clone(), json!({})).await;
    assert_eq!(cost, 2);
    assert_eq!(paths(&full).len(), 50);
    let (last, cost) = measured(replaced.clone(), json!({"cursor": full["next_cursor"]})).await;
    assert_eq!(cost, 2);
    assert_eq!(paths(&last), ["t_50"], "the replaced table is not listed");
    let (gone, cost) = measured(replaced.clone(), json!({"path": "swap"})).await;
    assert_eq!((gone, cost), (json!({"items": []}), 2));
    let _ = capture.take_submissions();
    let (status, file) = files(&server, &jwt, &next_id, "path=swap").await;
    assert_eq!(status, StatusCode::OK, "{file}");
    assert_eq!(paths(&file), ["swap"]);
    // The file's own reference is the later one, whenever its bytes were stored.
    let order = |output: &Value| {
        ["run_sequence", "record_ordinal"].map(|key| output[key].as_i64().expect("a position"))
    };
    assert!(
        order(&file["items"][0]) > order(&last["items"][0]),
        "{file} follows {last}"
    );
    assert_eq!(capture.take_submissions(), 3);
    let (status, mixed) = files(&server, &jwt, &next_id, "path=swap&limit=1").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{mixed}");
    // The stale identity is refused after the Run and its path, before any row.
    for (path, uid) in [("swap", &swapped), ("t_00", &audit)] {
        let _ = capture.take_submissions();
        let body = json!({"path": path, "table_uid": uid});
        let (status, stale) = post(&server, admin, &format!("{next_id}/table-preview"), body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{stale}");
        assert_eq!(stale["details"]["field"], "table_uid", "{stale}");
        assert_eq!(capture.take_submissions(), 2);
    }

    // A preview holds the Run's own rows, typed, and says when more exist.
    let preview_of = |path: &str, uid: &Value| json!({"path": path, "table_uid": uid});
    let previews = format!("{wide_id}/table-preview");
    let (rows, cost) = measured(previews.clone(), preview_of("predictions", &bound)).await;
    assert_eq!(cost, 3);
    let columns: Vec<_> = rows["columns"]
        .as_array()
        .expect("columns")
        .iter()
        .map(|column| (&column["name"], &column["data_type"]))
        .collect();
    assert_eq!(
        columns,
        [
            (&json!("label"), &json!("Utf8")),
            (&json!("score"), &json!("Int64"))
        ]
    );
    assert_eq!(rows["truncated"], true);
    let shown = rows["rows"].as_array().expect("rows");
    assert_eq!(shown.len(), 50);
    assert!(
        shown.iter().all(|row| row[0]
            .as_str()
            .is_some_and(|label| label.starts_with("wide-"))),
        "another Run's rows share the table: {rows}"
    );
    let (few, cost) = measured(
        format!("{bare_id}/table-preview"),
        preview_of("predictions", &bound),
    )
    .await;
    assert_eq!(cost, 3);
    assert_eq!(few["truncated"], false);
    assert_eq!(few["rows"].as_array().map(Vec::len), Some(3));
    let (empty, cost) = measured(previews.clone(), preview_of("audit", &audit)).await;
    assert_eq!(cost, 3);
    assert_eq!(
        empty["columns"], rows["columns"],
        "an empty table keeps its columns"
    );
    assert_eq!(empty["rows"], json!([]));

    // Nothing above came from write coordination, so it all still answers without it.
    let mut conn = server
        .tenant_conn_for(server.data_tenant_id())
        .await
        .expect("tenant connection opens");
    sqlx::query("DELETE FROM wyrd.experiment_runs")
        .execute(&mut **conn.transaction())
        .await
        .expect("the coordination rows delete");
    conn.commit().await.expect("the deletion commits");
    let (after, _) = measured("compare".into(), compare(&[&wide_id, &bare_id])).await;
    assert_eq!(after["runs"], json!([{"run": wide_run}, {"run": bare_run}]));
    assert_eq!(measured(tables.clone(), json!({})).await.0, listed);
    let (again, _) = measured(previews.clone(), preview_of("audit", &audit)).await;
    assert_eq!(again, empty);

    // Without the Run nothing answers; without the table only its rows are withheld.
    let bodies = || {
        [
            ("compare".to_owned(), compare(&[&wide_id, &bare_id])),
            ("metric-histories".to_owned(), curves(vec![loss(None)])),
            (hardware.clone(), json!({})),
            (tables.clone(), json!({})),
            (previews.clone(), preview_of("predictions", &bound)),
        ]
    };
    let denied = reader(&server, "tracking-denied", &[]).await;
    for (path, body) in bodies() {
        let (status, refusal) = post(&server, (admin.0, &denied), &path, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {refusal}");
        assert_eq!(refusal["code"], "WYRD_PERMISSION_403_DENIED_RBAC");
    }
    server
        .seed_role("tracking_cards_only", &[Permission::card_read()])
        .await
        .expect("role seeds");
    let cards_only = reader(&server, "tracking-cards-only", &["tracking_cards_only"]).await;
    for (path, body) in bodies() {
        let preview = path == previews;
        let (status, answer) = post(&server, (admin.0, &cards_only), &path, body).await;
        if preview {
            assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
            assert_eq!(answer.get("rows"), None);
        } else {
            assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        }
    }
    let tenant = server
        .seed_tenant("tracking-foreign")
        .await
        .expect("another tenant seeds");
    let Bootstrap::User { jwt: foreign, .. } = server
        .bootstrap_user_in_tenant(tenant, "tracking-foreign", &["admin"])
        .await
        .expect("a foreign admin bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    for (path, body) in bodies() {
        let (status, answer) = post(&server, ("tracking-foreign", &foreign), &path, body).await;
        let text = answer.to_string();
        assert!(
            text.contains("WYRD_EXPERIMENT_404_RUN_NOT_FOUND"),
            "{path}: {text}"
        );
        assert!(!text.contains("churn"), "{path}: {text}");
        let batched = path == "compare" || path == "metric-histories";
        let expected = if batched {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(status, expected, "{path}: {text}");
    }
}

/// A caller whose grant is revoked while Bifrost is still answering receives
/// none of what was read: every protected Run read is refused, although each
/// passed its permission check and reads under the SYSTEM principal.
///
/// # Panics
/// Panics when a granted read fails, or a read that outlives its caller's
/// grant answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_outlives_its_callers_grant_answers_nothing() {
    let (server, client) = connected(WyrdTestServer::builder()).await;
    let experiments = Experiments::connect_with(&client)
        .await
        .expect("handle connects");
    let run = trial(&experiments, "guarded").await;
    let run_id = run.run_id().clone();
    let table = run
        .log_table("predictions", &labelled("guarded", 3), None)
        .await
        .expect("a table logs");
    run.log_text("a file", "notes").await.expect("a file logs");
    experiments
        .record(
            &run_id,
            &RecordRunRequest {
                metrics: samples("loss", 3),
                hardware: Some(HardwareRecording {
                    enabled: true,
                    ..HardwareRecording::default()
                }),
                hardware_measurements: vec![HardwareMeasurement {
                    name: "cpu.utilization".to_owned(),
                    value: 0.5,
                    observed_at: at(0),
                }],
                ..batch()
            },
        )
        .await
        .expect("the history records");
    run.end(RunStatus::Finished).await.expect("the Run ends");
    let experiment = complete(&experiments, &run_id)
        .await
        .summary
        .experiment_ref
        .uid
        .expect("a UID");
    server.flush_bifrost().await.expect("Bifrost flushes");

    server
        .seed_role(
            "tracking_guarded",
            &[Permission::card_read(), Permission::bifrost_query_read()],
        )
        .await
        .expect("role seeds");
    let principal = server
        .bootstrap_user("tracking-guarded", &[])
        .await
        .expect("a reader bootstraps");
    let Bootstrap::User { jwt, .. } = &principal else {
        panic!("user bootstrap returned a machine principal");
    };
    let send = async |path: &str, body: Option<&Value>| {
        let uri = format!("/v1/tenants/test-tenant-1/experiments/runs/{path}");
        let request = match body {
            None => Request::get(uri).body(Body::empty()),
            Some(body) => Request::post(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string())),
        };
        let response = server
            .oneshot_authenticated(jwt, request.expect("a request"))
            .await
            .expect("route responds");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("the body reads");
        (
            status,
            serde_json::from_slice::<Value>(&body).expect("the body is JSON"),
        )
    };
    let reads = [
        (String::new(), None),
        ("/metrics/loss".to_owned(), None),
        ("/artifacts".to_owned(), None),
        ("/files".to_owned(), None),
        ("/hardware".to_owned(), Some(json!({}))),
        ("/tables".to_owned(), Some(json!({}))),
        (
            "/table-preview".to_owned(),
            Some(json!({"path": "predictions", "table_uid": table.table_uid})),
        ),
    ]
    .map(|(suffix, body)| (format!("{run_id}{suffix}"), body))
    .into_iter()
    .chain([
        ("search".to_owned(), Some(json!({}))),
        (
            "compare".to_owned(),
            Some(json!({"experiment_uid": experiment, "run_ids": [run_id, Uuid::now_v7()]})),
        ),
        (
            "metric-histories".to_owned(),
            Some(json!({"series": [{"run_id": run_id, "name": "loss"}]})),
        ),
    ]);
    for (path, body) in reads {
        server
            .grant_role(&principal, "tracking_guarded")
            .await
            .expect("the role is granted");
        let granted =
            within_propagation(&StatusCode::OK, async || send(&path, body.as_ref()).await.0).await;
        assert_eq!(granted, StatusCode::OK, "{path}");

        let park = server.park_next_query_after_rows().expect("park");
        let ((status, answer), ()) = tokio::join!(send(&path, body.as_ref()), async {
            tokio::time::timeout(VISIBLE, park.wait_entered())
                .await
                .expect("the read reaches its rows");
            server
                .revoke_role(&principal, "tracking_guarded")
                .await
                .expect("the role is revoked");
            // A new request is refused once this server knows of the revocation.
            let refused = within_propagation(&StatusCode::FORBIDDEN, async || {
                send(&path, body.as_ref()).await.0
            })
            .await;
            park.resume();
            assert_eq!(refused, StatusCode::FORBIDDEN, "{path}");
        });
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {answer}");
        assert_eq!(answer["code"], "WYRD_PERMISSION_401_UNAUTHENTICATED");
        assert_eq!(answer["details"]["reason"], "authority_changed");
    }
}
