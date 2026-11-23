//! Experiment tracking reads and recording against a bound server with real
//! Postgres and Bifrost.
//!
//! A recorded Run is read from Bifrost alone: its reads survive the loss of
//! its write-coordination row, a failed or degraded query is never answered
//! as a page or as a complete recording, and a recording Scribe took only
//! part of is never acknowledged.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use secrecy::SecretString;
use vala_bifrost_redux::gate::limits::IngestLimits;
use wyrd_client::WyrdClient;
use wyrd_client::auth::AuthMiddleware;
use wyrd_client::cards::{CardRef, Cards};
use wyrd_client::config::ClientConfig;
use wyrd_client::experiments::{
    CardAssociation, CardRole, ExperimentRun, ExperimentSelector, Experiments, Metric,
    MetricHistoryQuery, Parameter, Recording, RunArtifactsQuery, RunId, RunQuery, RunRecord,
    RunStatus, StartRun,
};
use wyrd_client::transport::HttpTransport;
use wyrd_client::transport::config::HttpConfig;
use wyrd_client::transport::credential::ResolvedCredential;
use wyrd_server::oracle::set_tail_listing_unavailable_for_table_for_test;
use wyrd_testing::{Bootstrap, WyrdTestServer, WyrdTestServerBuilder};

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
    let (server, _, client) = authenticated(builder).await;
    (server, client)
}

/// Start `builder`'s bound server and return it with an administrator's
/// access token and client.
///
/// # Panics
/// Panics when the server, the administrator, or the client cannot start.
async fn authenticated(builder: WyrdTestServerBuilder) -> (WyrdTestServer, String, WyrdClient) {
    let server = builder.start_bound().await.expect("bound server starts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("tracking-admin", &["admin"])
        .await
        .expect("admin bootstraps")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let config = ClientConfig {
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
    let card = tree.path().join("weights.yaml");
    std::fs::write(
        &card,
        "apiVersion: wyrd/v1\nkind: Artifact\nmetadata:\n  name: churn-weights\nspec:\n  \
         artifact_kind: document\n  content_type: application/pdf\n",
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
    run.log_card(CardAssociation {
        card: weights,
        role: CardRole::Output,
        context: None,
        path: Some("weights/final".to_owned()),
    })
    .expect("the output queues");
    run.end(RunStatus::Finished).await.expect("the Run ends");
    complete(experiments, &run_id).await
}

/// Read `run_id` until its recording is complete.
///
/// # Panics
/// Panics when a read fails or the recording is not complete within
/// [`VISIBLE`].
async fn complete(experiments: &Experiments, run_id: &RunId) -> RunRecord {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let record = experiments.get_run(run_id).await;
        if let Ok(record) = &record
            && record.summary.recording == Recording::Complete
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

/// The search for complete recordings only.
fn complete_only() -> RunQuery {
    RunQuery {
        experiment: Some(ExperimentSelector::Name(
            EXPERIMENT.parse().expect("a Card name"),
        )),
        include_pending: false,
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
            Request::get(format!("/v1/experiments/runs/{run_id}"))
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

    // Published, the Run is read without the live source, never as complete.
    server.flush_bifrost().await.expect("Bifrost flushes");
    server.set_tail_discovery_unavailable_for_test(true);
    let degraded = experiments.get_run(&run_id).await;
    let refused = experiments.search_runs(&complete_only()).await;
    server.set_tail_discovery_unavailable_for_test(false);
    assert_eq!(
        degraded.expect("a degraded read answers").summary.recording,
        Recording::Pending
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
    let with_pending = RunQuery {
        include_pending: true,
        ..complete_only()
    };

    // Each read's completeness query lists every tracking table, so the
    // outage starts once the queries before hydration listed the table: the
    // one completeness query of a Run read, its history or its outputs, and of
    // a search including pending Runs; a complete-only search's selecting
    // page also counts complete recordings and then confirms them, so three.
    let degraded = |table: &'static str, listed: usize| {
        set_tail_listing_unavailable_for_table_for_test(Some((table, listed)));
    };
    degraded("metrics", 1);
    let read = experiments.get_run(&run_id).await;
    degraded("metrics", 3);
    let refused = experiments.search_runs(&complete_only()).await;
    degraded("metrics", 1);
    let pending = experiments.search_runs(&with_pending).await;
    degraded("metrics", 1);
    let history = experiments
        .get_metric_history(&run_id, "auc", &MetricHistoryQuery::default())
        .await;
    degraded("associations", 1);
    let outputs = experiments
        .list_artifacts(&run_id, &RunArtifactsQuery::default())
        .await;
    set_tail_listing_unavailable_for_table_for_test(None);

    assert_eq!(
        read.expect("a degraded read answers").summary.recording,
        Recording::Pending
    );
    assert_eq!(
        refused
            .expect_err("a degraded query certifies no complete recording")
            .code(),
        "WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE"
    );
    let pending = pending.expect("a search including pending Runs answers");
    assert_eq!(
        (
            pending.recording,
            pending
                .items
                .iter()
                .map(|item| item.recording)
                .collect::<Vec<_>>()
        ),
        (Recording::Pending, vec![Recording::Pending])
    );
    let history = history.expect("a degraded history answers");
    assert_eq!(
        (history.recording, history.items.len()),
        (Recording::Pending, 2)
    );
    let outputs = outputs.expect("degraded outputs answer");
    assert_eq!(
        (outputs.recording, outputs.items.len()),
        (Recording::Pending, 1)
    );

    assert_eq!(
        experiments.get_run(&run_id).await.expect("the Run reads"),
        record
    );
    let found = experiments
        .search_runs(&complete_only())
        .await
        .expect("the search reads");
    assert_eq!(found.recording, Recording::Complete);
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
