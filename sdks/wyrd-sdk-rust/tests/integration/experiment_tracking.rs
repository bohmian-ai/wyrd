//! A scientist records trials of an Experiment and reads them back: each
//! start is one fresh Run, values queue locally and arrive in the
//! background, and only `end` closes a Run.

use std::sync::Arc;
use std::time::Duration;

use arrow::array::{ArrayRef, Float64Array, NullArray, StringArray, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;

use wyrd_ai::Bifrost;
use wyrd_ai::bifrost::{BifrostOptions, PhysicalLayoutWire, QueryParam};
use wyrd_ai::cards::{CardKind, CardRef, CardSelector, Cards, ListCardsRequest};
use wyrd_ai::experiments::{
    CardFilter, Comparison, ExperimentRun, ExperimentSelector, ExperimentSource, Experiments,
    HardwareMeasurement, Metric, MetricHistoryOrder, MetricHistoryQuery, MetricPoint,
    MetricPredicate, Page, Parameter, ParameterValue, RecordRunRequest, ResumeRun, RunArtifact,
    RunArtifactsQuery, RunId, RunQuery, RunRecord, RunSort, RunStatus, SortDirection, SourceFilter,
    StartRun, TableData,
};
use wyrd_ai::verify::{Data, Experiment, Model};
use wyrd_testing::WyrdTestServer;
use wyrd_testing::github::GithubAppMock;

use crate::support::Deployment;

/// How long a read may take to show records the server accepted.
const VISIBLE: Duration = Duration::from_secs(60);

/// The administrator's tracking handle.
fn tracking(deployment: &Deployment) -> Experiments {
    deployment.admin().experiments()
}

/// Start one trial of the Experiment named `experiment`.
///
/// # Panics
/// Panics when the start is refused.
async fn trial(experiments: &Experiments, experiment: &str, run_name: &str) -> ExperimentRun {
    let start = StartRun::builder(experiment)
        .run_name(run_name)
        .build()
        .expect("the start is valid");
    experiments.start_run(start).await.expect("the Run starts")
}

/// Declare a Model named `name` and return its exact reference.
///
/// # Panics
/// Panics when the declaration is refused.
async fn model(cards: &Cards, name: &str) -> CardRef {
    cards
        .declare(
            Model::new(name, None)
                .interface(serde_json::json!({"kind": "Custom", "meta": {"framework_version": "0.1.0", "loader_module": "assistant", "loader_class": "LatencyModel", "extra": {}}}))
                .task_type("Other")
                .signature(serde_json::json!({"inputs": [{"name": "latency", "dtype": "float64"}], "outputs": [{"name": "score", "dtype": "float64"}]})),
        )
        .await
        .expect("a Model declares")
        .root
}

/// Declare a Data Card named `name` and return its exact reference.
///
/// # Panics
/// Panics when the declaration is refused.
async fn data(cards: &Cards, name: &str) -> CardRef {
    cards
        .declare(
            Data::new(name, None)
                .interface(serde_json::json!({"kind": "Parquet", "meta": {"compression": "Snappy"}}))
                .schema(serde_json::json!({"columns": [{"name": "latency", "dtype": "float64"}]}))
                .stats(serde_json::json!({"row_count": 1, "col_count": 1, "byte_count": 1, "sha256": "c4f7700b380aff2662e88d034154d1890c33d3c12c8dda1a0ca9481f43bb9906"})),
        )
        .await
        .expect("a Data declares")
        .root
}

/// A deployment whose tenant is connected to a GitHub installation holding
/// `acme/ranking`, with that repository declared as a Repository Card.
///
/// # Panics
/// Panics when the deployment cannot start, the connection fails, or the
/// declaration is refused.
async fn with_repository() -> (GithubAppMock, Deployment, CardRef) {
    let mock = GithubAppMock::start().expect("the GitHub mock starts");
    mock.add_installation(101, &[(2, "acme/ranking")]);
    mock.add_user("octo", &[101]);
    mock.sign_in("octo");
    mock.install_target(101);
    let deployment =
        Deployment::start_with(WyrdTestServer::builder().with_github_app_for_test(&mock)).await;
    let (username, password, key) = deployment
        .password_user_key("github_admin", &["admin"])
        .await;
    deployment.connect_github(&username, &password, &key).await;

    let dir = tempfile::tempdir().expect("a directory is created");
    let path = dir.path().join("repository.yaml");
    std::fs::write(
        &path,
        "apiVersion: wyrd/v1\nkind: Repository\nmetadata:\n  name: ranking-code\nspec:\n  repository_id: \"2\"\n",
    )
    .expect("the Card file is written");
    let repository = deployment
        .cards()
        .await
        .declare_from_path(&path)
        .await
        .expect("a Repository declares")
        .root;
    (mock, deployment, repository)
}

/// The names of the Runs on the page `query` selects, in the order returned.
///
/// # Panics
/// Panics when the search fails.
async fn found(experiments: &Experiments, query: RunQuery) -> Vec<String> {
    experiments
        .search_runs(&query)
        .await
        .expect("the search answers")
        .items
        .into_iter()
        .filter_map(|run| run.run_name)
        .collect()
}

/// Read `run_id` until `ready` accepts the record.
///
/// # Panics
/// Panics when a read fails or no record is accepted within [`VISIBLE`].
async fn read_until(
    experiments: &Experiments,
    run_id: &RunId,
    ready: impl Fn(&RunRecord) -> bool,
) -> RunRecord {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        match experiments.get_run(run_id).await {
            Ok(record) if ready(&record) => return record,
            Ok(record) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "Run {run_id} never reached the expected state: {record:?}"
                );
            }
            Err(error) if error.code() == "WYRD_EXPERIMENT_404_RUN_NOT_FOUND" => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "Run {run_id} never became visible: {error}"
                );
            }
            Err(error) => panic!("the Run read failed: {error}"),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// List artifacts of `run_id` until `ready` accepts the page.
///
/// # Panics
/// Panics when a read fails or no artifact list is accepted within [`VISIBLE`].
async fn artifacts_until(
    experiments: &Experiments,
    run_id: &RunId,
    ready: impl Fn(&[RunArtifact]) -> bool,
) -> Vec<RunArtifact> {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        match experiments
            .list_artifacts(run_id, &RunArtifactsQuery::default())
            .await
        {
            Ok(page) if ready(&page.items) => return page.items,
            Ok(page) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "Run {run_id} artifacts never reached expected state: {:?}",
                    page.items
                );
            }
            Err(error) if error.code() == "WYRD_EXPERIMENT_404_RUN_NOT_FOUND" => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "Run {run_id} never became visible: {error}"
                );
            }
            Err(error) => panic!("the artifact list failed: {error}"),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// A started trial keeps its exact Experiment and Run identity, and what it
/// logged reads back once the finished Run reports its recording complete.
///
/// # Panics
/// Panics when the Run or its values do not read back as recorded.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn trial_records_and_reads_back() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);

    let run = trial(&experiments, "churn_prediction", "depth-8").await;
    let run_id = run.run_id().clone();
    let experiment = run.experiment_ref().clone();
    assert_eq!(experiment.kind, CardKind::Experiment);
    assert_eq!(experiment.name.as_str(), "churn_prediction");
    let started = read_until(&experiments, &run_id, |_| true).await;
    assert_eq!(started.summary.status, RunStatus::Running);
    assert_eq!(started.summary.run_name.as_deref(), Some("depth-8"));

    run.log_parameter(Parameter::new("max_depth", 8_i64).expect("valid"))
        .expect("the parameter queues");
    run.log_metric(
        Metric::new("auc", 0.91)
            .and_then(|metric| metric.with_step(1))
            .expect("valid"),
    )
    .expect("the metric queues");
    let ended = run.end(RunStatus::Finished).await.expect("the Run ends");
    assert_eq!(ended.run_id, run_id);
    assert_eq!(ended.status, RunStatus::Finished);

    let record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished
            && record.summary.parameters.contains_key("max_depth")
            && !record.summary.metrics.is_empty()
    })
    .await;
    assert_eq!(record.summary.experiment_ref, experiment);
    assert_eq!(record.summary.status, RunStatus::Finished);
    assert!(
        record
            .summary
            .ended_at
            .is_some_and(|ended| ended >= record.summary.started_at)
    );
    assert_eq!(
        record.summary.parameters.get("max_depth"),
        Some(&ParameterValue::Int(8))
    );
    let [auc] = record.summary.metrics.as_slice() else {
        panic!(
            "one metric series is recorded: {:?}",
            record.summary.metrics
        );
    };
    assert_eq!((auc.name.as_str(), auc.value, auc.step), ("auc", 0.91, 1));

    let history = experiments
        .get_metric_history(&run_id, "auc", &MetricHistoryQuery::default())
        .await
        .expect("the history reads");
    assert_eq!(history.items.len(), 1);
}

/// Each start is a fresh Run with its own history; an exact reference is
/// used as given, a child names a running parent of the same exact
/// Experiment, and a read never creates a Run or an Experiment.
///
/// # Panics
/// Panics when trials share history, a refused start creates anything, or a
/// read starts a writer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn trials_are_independent_and_parents_are_explicit() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let cards = Cards::connect_with(&deployment.admin())
        .await
        .expect("handle connects");

    // Reads of things that do not exist start nothing.
    let unknown = RunId::new();
    let missing = experiments
        .get_run(&unknown)
        .await
        .expect_err("no such Run");
    assert_eq!(missing.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");
    let resumed = experiments
        .resume_run(&unknown, ResumeRun::default())
        .await
        .expect_err("no such Run");
    assert_eq!(resumed.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");
    cards
        .get(CardSelector::Named {
            kind: CardKind::Experiment,
            name: "churn_prediction".parse().expect("a Card name"),
            version: None,
        })
        .await
        .expect_err("a read declared no Experiment");

    let first = trial(&experiments, "churn_prediction", "depth-8").await;
    let second = trial(&experiments, "churn_prediction", "depth-4").await;
    assert_ne!(first.run_id(), second.run_id());
    assert_eq!(first.experiment_ref(), second.experiment_ref());
    let experiment = first.experiment_ref().clone();

    first
        .log_parameter(Parameter::new("max_depth", 8_i64).expect("valid"))
        .expect("the parameter queues");
    second
        .log_parameter(Parameter::new("max_depth", 4_i64).expect("valid"))
        .expect("the parameter queues");

    // An exact reference starts in that version; a missing one is not declared.
    let exact = experiments
        .start_run(StartRun::exact(experiment.clone()).build().expect("valid"))
        .await
        .expect("the exact Experiment starts a Run");
    assert_eq!(exact.experiment_ref(), &experiment);
    let mut absent = experiment.clone();
    absent.name = "never_declared".parse().expect("a Card name");
    absent.uid = None;
    experiments
        .start_run(StartRun::exact(absent).build().expect("valid"))
        .await
        .expect_err("an exact reference is never created");
    cards
        .get(CardSelector::Named {
            kind: CardKind::Experiment,
            name: "never_declared".parse().expect("a Card name"),
            version: None,
        })
        .await
        .expect_err("the refused start declared nothing");

    // A child names a running parent of the same exact Experiment.
    let child = experiments
        .start_run(
            StartRun::builder("churn_prediction")
                .run_name("fold-1")
                .parent(first.run_id().clone())
                .build()
                .expect("valid"),
        )
        .await
        .expect("the child starts");
    let child_record = experiments
        .get_run(child.run_id())
        .await
        .expect("the child reads");
    assert_eq!(
        child_record.summary.parent_run_id.as_ref(),
        Some(first.run_id())
    );
    assert_eq!(child_record.summary.experiment_ref, experiment);

    let orphan = experiments
        .start_run(
            StartRun::builder("churn_prediction")
                .parent(unknown)
                .build()
                .expect("valid"),
        )
        .await
        .expect_err("a missing parent starts no child");
    assert_eq!(orphan.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");
    let elsewhere = experiments
        .start_run(
            StartRun::builder("fraud_detection")
                .parent(first.run_id().clone())
                .build()
                .expect("valid"),
        )
        .await
        .expect_err("a parent of another Experiment starts no child");
    assert_eq!(elsewhere.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");

    let first_id = first.run_id().clone();
    let second_id = second.run_id().clone();
    first
        .end(RunStatus::Finished)
        .await
        .expect("the first trial ends");
    second
        .end(RunStatus::Failed)
        .await
        .expect("the second trial ends");
    let closed = experiments
        .start_run(
            StartRun::builder("churn_prediction")
                .parent(first_id.clone())
                .build()
                .expect("valid"),
        )
        .await
        .expect_err("a closed parent starts no child");
    assert_eq!(closed.code(), "WYRD_EXPERIMENT_409_RUN_CLOSED");

    // Each trial kept its own history.
    let first_record = read_until(&experiments, &first_id, |record| {
        record.summary.status == RunStatus::Finished
            && record.summary.parameters.contains_key("max_depth")
    })
    .await;
    let second_record = read_until(&experiments, &second_id, |record| {
        record.summary.status == RunStatus::Failed
            && record.summary.parameters.contains_key("max_depth")
    })
    .await;
    assert_eq!(
        first_record.summary.parameters.get("max_depth"),
        Some(&ParameterValue::Int(8))
    );
    assert_eq!(
        second_record.summary.parameters.get("max_depth"),
        Some(&ParameterValue::Int(4))
    );
    assert_eq!(second_record.summary.status, RunStatus::Failed);
}

/// Read `run_id`'s history of `metric` until it holds `points` observations.
///
/// # Panics
/// Panics when a read fails or the observations never become visible
/// within [`VISIBLE`].
async fn history_until(
    experiments: &Experiments,
    run_id: &RunId,
    metric: &str,
    points: usize,
) -> Page<MetricPoint> {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        match experiments
            .get_metric_history(run_id, metric, &MetricHistoryQuery::default())
            .await
        {
            Ok(history) if history.items.len() >= points => return history,
            Ok(history) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "Run {run_id} never showed {points} observations of {metric}: {history:?}"
                );
            }
            Err(error) if error.code() == "WYRD_EXPERIMENT_404_RUN_NOT_FOUND" => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "Run {run_id} never became visible: {error}"
                );
            }
            Err(error) => panic!("the history read failed: {error}"),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// A running trial that logs one sample and then stays silent is readable
/// before it ends, without any flush; later and repeated samples keep their
/// full history, and the latest value of a series is the one at the largest
/// step, then the latest observation.
///
/// # Panics
/// Panics when the running Run's samples do not read back as logged.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn running_trial_is_readable_before_it_ends() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let run = trial(&experiments, "churn_prediction", "sparse").await;
    let run_id = run.run_id().clone();
    let observed = |second: u32| {
        chrono::DateTime::from_timestamp(1_800_000_000 + i64::from(second), 0)
            .expect("a valid instant")
    };
    let sample = |value: f64, step: i64, second: u32| {
        Metric::new("loss", value)
            .and_then(|metric| metric.with_step(step))
            .expect("valid")
            .with_timestamp(observed(second))
    };

    run.log_metric(sample(0.9, 1, 1))
        .expect("the sample queues");
    let first = history_until(&experiments, &run_id, "loss", 1).await;
    assert_eq!(first.items.len(), 1);
    let running = experiments.get_run(&run_id).await.expect("the Run reads");
    assert_eq!(running.summary.status, RunStatus::Running);

    // A later step, an earlier step logged late, and two more samples of the
    // largest step, the second of them observed before the first.
    run.log_metrics(&[
        sample(0.5, 3, 5),
        sample(0.7, 2, 6),
        sample(0.4, 3, 9),
        sample(0.45, 3, 7),
    ])
    .expect("the samples queue");
    let history = history_until(&experiments, &run_id, "loss", 5).await;
    let values: Vec<(f64, i64)> = history
        .items
        .iter()
        .map(|point| (point.value, point.step))
        .collect();
    assert_eq!(
        values,
        [(0.9, 1), (0.5, 3), (0.7, 2), (0.4, 3), (0.45, 3)],
        "every sample is kept, in recording order"
    );
    assert_eq!(history.items[3].timestamp, observed(9));
    assert!(
        history
            .items
            .iter()
            .all(|point| point.recorded_at >= running.summary.started_at)
    );

    let latest = experiments.get_run(&run_id).await.expect("the Run reads");
    let [loss] = latest.summary.metrics.as_slice() else {
        panic!("one series is recorded: {:?}", latest.summary.metrics);
    };
    assert_eq!(
        (loss.value, loss.step, loss.timestamp),
        (0.4, 3, observed(9))
    );
    assert_eq!(latest.summary.status, RunStatus::Running);

    let first_page = experiments
        .get_metric_history(
            &run_id,
            "loss",
            &MetricHistoryQuery {
                limit: Some(2),
                ..MetricHistoryQuery::default()
            },
        )
        .await
        .expect("the first page reads");
    assert_eq!(first_page.items.len(), 2);
    let rest = experiments
        .get_metric_history(
            &run_id,
            "loss",
            &MetricHistoryQuery {
                cursor: first_page.next_cursor.clone(),
                ..MetricHistoryQuery::default()
            },
        )
        .await
        .expect("the rest reads");
    assert_eq!(rest.items.len(), 3);
    assert_eq!(rest.next_cursor, None);
    assert_eq!(rest.items[0].value, 0.7);
}

/// One sample of `name` at `step`.
///
/// # Panics
/// Panics when the sample is invalid.
fn sample(name: &str, value: f64, step: i64) -> Metric {
    Metric::new(name, value)
        .and_then(|metric| metric.with_step(step))
        .expect("valid")
}

/// A handle stopped without ending leaves its Run unfinished; the next
/// writer resumes the same Run with its metadata, parameters, and outputs,
/// and only an explicit end closes it, once and with one status.
///
/// # Panics
/// Panics when a lifecycle transition is not answered as specified.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn stopped_trial_resumes_and_ends_once() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let start = StartRun::builder("churn_prediction")
        .run_name("interrupted")
        .description("first attempt")
        .label("team", "growth")
        .build()
        .expect("the start is valid");
    let run = experiments.start_run(start).await.expect("the Run starts");
    let run_id = run.run_id().clone();
    assert_eq!(run.run_name(), Some("interrupted"));
    assert_eq!(run.status(), RunStatus::Running);
    run.log_parameter(Parameter::new("max_depth", 8_i64).expect("valid"))
        .expect("the parameter queues");
    let weights = run
        .log_text("weights-v1", "model/weights")
        .await
        .expect("the output publishes");
    run.log_metric(sample("auc", 0.8, 1))
        .expect("the sample queues");
    history_until(&experiments, &run_id, "auc", 1).await;

    // The first writer stops without ending: nothing claims success.
    drop(run);
    let stopped = experiments.get_run(&run_id).await.expect("the Run reads");
    assert_eq!(stopped.summary.status, RunStatus::Running);
    assert_eq!(stopped.summary.ended_at, None);

    let resumed = experiments
        .resume_run(&run_id, ResumeRun::default())
        .await
        .expect("the Run resumes");
    assert_eq!(resumed.run_id(), &run_id);
    assert_eq!(resumed.run_name(), Some("interrupted"));
    assert_eq!(resumed.status(), RunStatus::Running);
    let kept = read_until(&experiments, &run_id, |record| {
        record.summary.parameters.contains_key("max_depth")
    })
    .await;
    assert_eq!(kept.summary.run_name.as_deref(), Some("interrupted"));
    assert_eq!(kept.summary.description.as_deref(), Some("first attempt"));
    assert_eq!(
        kept.summary
            .labels
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect::<Vec<_>>(),
        [("team", "growth")]
    );
    assert_eq!(
        kept.summary.parameters.get("max_depth"),
        Some(&ParameterValue::Int(8))
    );
    let outputs = artifacts_until(&experiments, &run_id, |items| !items.is_empty()).await;
    let [output] = outputs.as_slice() else {
        panic!("one output is recorded: {outputs:?}");
    };
    assert_eq!(output.path(), "model/weights");
    let RunArtifact::File { storage_path, .. } = output else {
        panic!("expected a file artifact: {output:?}");
    };
    assert!(
        storage_path.contains(&weights.uid.as_ref().expect("uid").to_string()),
        "{storage_path} references {weights}"
    );
    assert!(output.current());

    // Handles for the transitions that follow the first end. Only one of
    // them records at a time.
    let again = experiments
        .resume_run(&run_id, ResumeRun::default())
        .await
        .expect("resumes");
    let other = experiments
        .resume_run(&run_id, ResumeRun::default())
        .await
        .expect("resumes");
    let late = experiments
        .resume_run(&run_id, ResumeRun::default())
        .await
        .expect("resumes");

    resumed
        .log_metric(sample("auc", 0.9, 2))
        .expect("the sample queues");
    let ended = resumed
        .end(RunStatus::Finished)
        .await
        .expect("the Run ends");
    assert_eq!(ended.status, RunStatus::Finished);
    let replayed = again
        .end(RunStatus::Finished)
        .await
        .expect("ending with the same status again succeeds");
    assert_eq!(replayed.ended_at, ended.ended_at);
    let conflicting = other
        .end(RunStatus::Failed)
        .await
        .expect_err("another terminal status is refused");
    assert_eq!(conflicting.code(), "WYRD_EXPERIMENT_409_STATUS_CONFLICT");
    late.log_metric(sample("auc", 0.99, 3))
        .expect("the queue accepts locally");
    let closed = late
        .end(RunStatus::Finished)
        .await
        .expect_err("a record after the end is refused");
    assert_eq!(closed.code(), "WYRD_EXPERIMENT_409_RUN_CLOSED");
    let refused = experiments
        .resume_run(&run_id, ResumeRun::default())
        .await
        .expect_err("an ended Run does not resume");
    assert_eq!(refused.code(), "WYRD_EXPERIMENT_409_RUN_CLOSED");
    let missing = experiments
        .resume_run(&RunId::new(), ResumeRun::default())
        .await
        .expect_err("an unknown Run does not resume");
    assert_eq!(missing.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");

    let record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;
    assert_eq!(record.summary.status, RunStatus::Finished);
    let history = history_until(&experiments, &run_id, "auc", 2).await;
    assert_eq!(
        history
            .items
            .iter()
            .map(|point| point.step)
            .collect::<Vec<_>>(),
        [1, 2],
        "the refused late sample is not recorded"
    );

    for status in [RunStatus::Failed, RunStatus::Killed] {
        let run = trial(&experiments, "churn_prediction", "short").await;
        let run_id = run.run_id().clone();
        assert_eq!(run.end(status).await.expect("the Run ends").status, status);
        let record = read_until(&experiments, &run_id, |record| {
            record.summary.status == status
        })
        .await;
        assert_eq!(record.summary.status, status);
    }
}

/// Typed records at the edges of their ranges are recorded as logged;
/// malformed records and an invalid description never queue; another value
/// of a fixed parameter is refused without changing what was recorded; and a
/// resumed handle keeps the values the Run already fixed.
///
/// # Panics
/// Panics when a record is accepted or refused other than as specified.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn refused_records_leave_history_unchanged() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let cards = deployment.cards().await;
    let model = model(&cards, "churn-model").await;
    let data = data(&cards, "churn-holdout").await;
    let exact = |card: &CardRef| CardRef {
        uid: None,
        ..card.clone()
    };

    // Malformed records are refused where they are built or logged.
    for refused in [
        Metric::new("", 1.0).err(),
        Metric::new("auc", f64::NAN).err(),
        Metric::new("auc", 1.0)
            .and_then(|metric| metric.with_step(-1))
            .err(),
        Parameter::new("", 1_i64).err(),
    ] {
        let refused = refused.expect("the malformed record is refused");
        assert_eq!(refused.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
    }

    let run = trial(&experiments, "churn_prediction", "typed").await;
    let run_id = run.run_id().clone();
    let reserved = run
        .set_label("wyrd.io/owner", "me")
        .expect_err("a reserved label is refused");
    assert_eq!(reserved.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
    // The caller keeps the batch it logged.
    let fixed = [
        Parameter::new("largest", i64::MAX).expect("valid"),
        Parameter::new("smallest", i64::MIN).expect("valid"),
        Parameter::new("rate", 0.25_f64).expect("valid"),
    ];
    run.log_parameters(&fixed).expect("the parameters queue");
    for card in [&model, &data] {
        run.log_card(exact(card))
            .await
            .expect("the card link queues");
    }
    run.log_metrics(&[
        sample("auc", 0.7, 1),
        sample("auc", 0.7, 1),
        sample("auc", 0.1, i64::MAX),
    ])
    .expect("the samples queue");
    let recorded = history_until(&experiments, &run_id, "auc", 3).await;
    assert_eq!(
        recorded.items.len(),
        3,
        "equal repeated samples stay distinct"
    );
    assert_eq!(recorded.items[2].step, i64::MAX);

    // An empty description is refused when it is set; nothing is queued.
    let empty = run
        .set_description(Some(String::new()))
        .expect_err("an empty description is refused when set");
    assert_eq!(empty.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");

    // Repeating an identical typed parameter succeeds locally; another value
    // of a fixed parameter is refused locally before enqueueing, and a
    // conflicting plural call leaves neither cache nor queue partially updated.
    run.log_parameter(Parameter::new("largest", i64::MAX).expect("valid"))
        .expect("identical repeat succeeds");
    let conflict = run
        .log_parameter(Parameter::new("largest", 1_i64).expect("valid"))
        .expect_err("another value of a fixed parameter is refused locally");
    assert_eq!(conflict.code(), "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT");
    let plural_conflict = run
        .log_parameters(&[
            Parameter::new("uncommitted", 42_i64).expect("valid"),
            Parameter::new("largest", 2_i64).expect("valid"),
        ])
        .expect_err("a conflicting plural call is refused atomically");
    assert_eq!(
        plural_conflict.code(),
        "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
    );
    // Because the plural call was atomic, "uncommitted" was not remembered.
    run.log_parameter(Parameter::new("uncommitted", 99_i64).expect("valid"))
        .expect("uncommitted parameter was not cached");
    let _ = read_until(&experiments, &run_id, |record| {
        record.summary.parameters.contains_key("largest")
            && record.summary.parameters.contains_key("uncommitted")
    })
    .await;
    drop(run);

    // A resumed handle seeds its parameter cache from visible readback:
    // identical repeat succeeds and a changed value fails locally.
    let resumed = experiments
        .resume_run(&run_id, ResumeRun::default())
        .await
        .expect("resumes");
    resumed
        .log_parameter(Parameter::new("largest", i64::MAX).expect("valid"))
        .expect("the same value succeeds locally");
    let resumed_conflict = resumed
        .log_parameter(Parameter::new("largest", 1_i64).expect("valid"))
        .expect_err("changed value fails locally after resume");
    assert_eq!(
        resumed_conflict.code(),
        "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
    );
    resumed
        .log_metric(sample("auc", 0.8, 2))
        .expect("a sample queues after the resume");
    resumed
        .end(RunStatus::Finished)
        .await
        .expect("the Run ends");
    let record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished && record.cards.len() == 2
    })
    .await;
    assert_eq!(
        record.summary.parameters,
        [
            ("largest".to_owned(), ParameterValue::Int(i64::MAX)),
            ("rate".to_owned(), ParameterValue::Float(0.25)),
            ("smallest".to_owned(), ParameterValue::Int(i64::MIN)),
            ("uncommitted".to_owned(), ParameterValue::Int(99)),
        ]
        .into_iter()
        .collect()
    );
    let history = history_until(&experiments, &run_id, "auc", 4).await;
    assert_eq!(history.items.len(), 4, "refused records recorded nothing");
    assert_eq!(record.summary.description, None);
    assert_eq!(record.cards.len(), 2);
}

/// Two finished trials and one running trial of an Experiment are found by
/// what was recorded on them: every filter must hold, latest and best are
/// separate orders, a Run without a metric never satisfies a comparison and
/// sorts last, pages continue in a stable order, and neither another tenant
/// nor a caller without read permission receives a Run.
///
/// # Panics
/// Panics when a search returns other Runs, or the same Runs in another
/// order, than the recorded values select.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn runs_are_found_by_what_they_recorded() {
    let (_github, deployment, repository) = with_repository().await;
    let experiments = tracking(&deployment);
    let cards = deployment.cards().await;
    let model = model(&cards, "ranker").await;
    let data = data(&cards, "ranking-holdout").await;
    let exact = |card: &CardRef| CardRef {
        uid: None,
        ..card.clone()
    };
    // The source address is recorded, never requested.
    let host = wiremock::MockServer::start().await;
    let source = ExperimentSource {
        repository: Some(repository.clone()),
        commit: Some("a1".repeat(20)),
        uri: Some(format!("{}/train.py", host.uri())),
        dirty: Some(false),
    };

    // The shallow trial: sourced, scored against the Model and Data.
    let start = StartRun::builder("ranking")
        .run_name("shallow")
        .label("team", "search")
        .source(source.clone())
        .build()
        .expect("the start is valid");
    let shallow = experiments.start_run(start).await.expect("the Run starts");
    let shallow_id = shallow.run_id().clone();
    let experiment = shallow.experiment_ref().clone();
    shallow
        .log_parameter(Parameter::new("max_depth", 4_i64).expect("valid"))
        .expect("the parameter queues");
    for card in [&model, &data] {
        shallow
            .log_card(exact(card))
            .await
            .expect("the card link queues");
    }
    for (value, step) in [(0.8, 1), (0.7, 2)] {
        let scored = Metric::new("auc", value)
            .and_then(|metric| metric.with_step(step))
            .expect("valid");
        shallow.log_metric(scored).expect("the metric queues");
    }
    // Changing a Run's labels and description leaves the Experiment as declared.
    shallow
        .set_label("stage", "tuned")
        .expect("the label queues");
    shallow
        .set_description(Some("four levels".to_owned()))
        .expect("the description queues");
    shallow
        .end(RunStatus::Finished)
        .await
        .expect("the Run ends");

    // The deep trial: no source, a better score, a second metric.
    let start = StartRun::builder("ranking")
        .run_name("deep")
        .label("team", "ads")
        .build()
        .expect("the start is valid");
    let deep = experiments.start_run(start).await.expect("the Run starts");
    let deep_id = deep.run_id().clone();
    deep.log_parameter(Parameter::new("max_depth", 8_i64).expect("valid"))
        .expect("the parameter queues");
    deep.log_card(exact(&data))
        .await
        .expect("the card link queues");
    deep.log_metrics(&[sample("auc", 0.9, 1), sample("loss", 0.1, 1)])
        .expect("the metrics queue");
    deep.end(RunStatus::Finished).await.expect("the Run ends");

    // The idle trial is still running and has no metric.
    let idle = trial(&experiments, "ranking", "idle").await;
    let idle_id = idle.run_id().clone();

    let shallow_record = read_until(&experiments, &shallow_id, |record| {
        record.summary.status == RunStatus::Finished
            && record.summary.parameters.contains_key("max_depth")
            && record.cards.len() == 2
            && !record.summary.metrics.is_empty()
    })
    .await;
    let deep_record = read_until(&experiments, &deep_id, |record| {
        record.summary.status == RunStatus::Finished
            && record.summary.parameters.contains_key("max_depth")
            && record.cards.len() == 1
            && record.summary.metrics.len() == 2
    })
    .await;
    let _ = read_until(&experiments, &idle_id, |_| true).await;

    // What each Run says of where it was produced is what it was given.
    assert_eq!(shallow_record.summary.source.as_ref(), Some(&source));
    assert_eq!(deep_record.summary.source, None);
    assert_eq!(
        serde_json::to_value(&shallow_record.summary.labels).expect("labels encode"),
        serde_json::json!({"stage": "tuned", "team": "search"})
    );
    assert_eq!(deep_record.summary.experiment_ref, experiment);
    assert_eq!(idle.experiment_ref(), &experiment);

    let all = || RunQuery {
        experiment: Some(ExperimentSelector::Exact(experiment.clone())),
        ..RunQuery::default()
    };
    let auc = |op: Comparison, value: f64| MetricPredicate {
        name: "auc".to_owned(),
        op,
        value,
    };
    let best = |direction: SortDirection| RunSort::Metric {
        name: "auc".to_owned(),
        direction,
    };

    // By default the latest finished Run comes first and a running Run last.
    let listed = found(&experiments, all()).await;
    assert_eq!(listed, ["deep", "shallow", "idle"]);

    // Every filter must hold.
    let labelled = |team: &str, depth: i64| RunQuery {
        labels: serde_json::from_value(serde_json::json!({"team": team})).expect("a valid label"),
        parameters: [("max_depth".to_owned(), ParameterValue::Int(depth))].into(),
        ..all()
    };
    assert_eq!(
        found(&experiments, labelled("search", 4)).await,
        ["shallow"]
    );
    assert_eq!(
        found(&experiments, labelled("search", 8)).await,
        Vec::<String>::new()
    );

    // A comparison reads the latest value; a Run without the metric never
    // satisfies one, not even "not equal".
    let scored = |predicate: MetricPredicate| RunQuery {
        metrics: vec![predicate],
        ..all()
    };
    assert_eq!(
        found(&experiments, scored(auc(Comparison::Gt, 0.75))).await,
        ["deep"]
    );
    assert_eq!(
        found(&experiments, scored(auc(Comparison::Lt, 0.75))).await,
        ["shallow"]
    );
    assert_eq!(
        found(&experiments, scored(auc(Comparison::Ne, 5.0))).await,
        ["deep", "shallow"]
    );

    // A card link is matched by exact Card identity.
    let associated = |card: &CardRef| RunQuery {
        cards: vec![CardFilter { card: exact(card) }],
        ..all()
    };
    assert_eq!(
        found(&experiments, associated(&data)).await,
        ["deep", "shallow"]
    );
    assert_eq!(found(&experiments, associated(&model)).await, ["shallow"]);

    // A source is matched by its exact Repository and commit.
    let produced = |commit: String| RunQuery {
        source: Some(SourceFilter {
            repository: exact(&repository),
            commit: Some(commit),
        }),
        ..all()
    };
    assert_eq!(
        found(&experiments, produced("a1".repeat(20))).await,
        ["shallow"]
    );
    assert_eq!(
        found(&experiments, produced("b2".repeat(20))).await,
        Vec::<String>::new()
    );

    // Latest finished and best are different questions.
    let latest = RunQuery {
        statuses: vec![RunStatus::Finished],
        limit: Some(1),
        ..all()
    };
    assert_eq!(found(&experiments, latest).await, ["deep"]);
    let ranked = |direction: SortDirection| RunQuery {
        sort: Some(best(direction)),
        ..all()
    };
    assert_eq!(
        found(&experiments, ranked(SortDirection::Desc)).await,
        ["deep", "shallow", "idle"]
    );
    assert_eq!(
        found(&experiments, ranked(SortDirection::Asc)).await,
        ["shallow", "deep", "idle"]
    );

    // Pages of one Run each continue in the same order and then stop.
    let mut paged = Vec::new();
    let mut cursor = None;
    for _ in 0..3 {
        let page = experiments
            .search_runs(&RunQuery {
                limit: Some(1),
                cursor: cursor.take(),
                ..ranked(SortDirection::Asc)
            })
            .await
            .expect("the page answers");
        paged.extend(page.items.into_iter().filter_map(|run| run.run_name));
        cursor = page.next_cursor;
    }
    assert_eq!(paged, ["shallow", "deep", "idle"]);
    assert_eq!(cursor, None);

    // A cursor continues only the query that returned it.
    let first = experiments
        .search_runs(&RunQuery {
            limit: Some(1),
            ..ranked(SortDirection::Asc)
        })
        .await
        .expect("the page answers");
    let reused = experiments
        .search_runs(&RunQuery {
            limit: Some(1),
            cursor: first.next_cursor,
            ..ranked(SortDirection::Desc)
        })
        .await
        .expect_err("a cursor of another query is refused");
    assert_eq!(reused.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");

    // The Experiment is still the one version the first start declared.
    let declared = cards
        .get(CardSelector::exact(experiment.clone()))
        .await
        .expect("the Experiment reads");
    assert_eq!(declared.metadata.name, experiment.name);
    assert!(
        host.received_requests()
            .await
            .expect("requests are recorded")
            .is_empty(),
        "the source address was requested"
    );

    // Another tenant finds and reads nothing.
    let foreign_key = deployment.other_tenant_admin("other-lab").await;
    let foreign = Experiments::connect_with(&deployment.client(&foreign_key))
        .await
        .expect("handle connects");
    assert_eq!(
        found(&foreign, RunQuery::default()).await,
        Vec::<String>::new()
    );
    let hidden = foreign
        .get_run(&shallow_id)
        .await
        .expect_err("another tenant's Run is absent");
    assert_eq!(hidden.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");

    // A caller without read permission is refused, not answered with less.
    let denied_key = deployment.key("no-tracking", &[]).await;
    let denied = Experiments::connect_with(&deployment.client(&denied_key))
        .await
        .expect("handle connects");
    let refused = denied
        .search_runs(&all())
        .await
        .expect_err("the search is denied");
    assert!(refused.code().contains("_403_"), "{refused:?}");

    idle.end(RunStatus::Killed).await.expect("the Run ends");
}

/// A scientist compares trials by what they recorded: a metric filter reads
/// the latest value of each trial's series of that name, parameters
/// keep their type, the latest labels replace the first, a child is found
/// by its parent, and a reference whose UID names another Card selects
/// nothing. A running trial is found before it ends but never as complete,
/// and what is read before the recorded rows are published is what is read
/// after.
///
/// # Panics
/// Panics when a search selects other trials than the recorded values do,
/// a value reads back changed, or publication changes an answer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn trials_are_compared_by_latest_metric_and_exact_identity() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let cards = deployment.cards().await;
    let ranker = model(&cards, "ranker").await;
    let reranker = model(&cards, "reranker").await;
    let holdout = data(&cards, "ranking-holdout").await;
    let exact = |card: &CardRef| CardRef {
        uid: None,
        ..card.clone()
    };
    let parameters = [
        ("max_depth", ParameterValue::Int(4)),
        ("rate", ParameterValue::Float(0.1)),
        ("booster", ParameterValue::Str("gbtree".to_owned())),
        ("shuffle", ParameterValue::Bool(true)),
        (
            "layers",
            ParameterValue::Json(serde_json::json!({"units": [64, 32], "dropout": 0.5})),
        ),
    ];

    // The wide trial's auc rises from 0.7 to 0.95.
    let start = StartRun::builder("ranking")
        .run_name("wide")
        .label("team", "search")
        .build()
        .expect("the start is valid");
    let wide = experiments.start_run(start).await.expect("the Run starts");
    let wide_id = wide.run_id().clone();
    let experiment = wide.experiment_ref().clone();
    for card in [&ranker, &reranker, &holdout] {
        wide.log_card(exact(card))
            .await
            .expect("the card link queues");
    }
    for (name, value) in &parameters {
        wide.log_parameter(Parameter::new(*name, value.clone()).expect("valid"))
            .expect("the parameter queues");
    }
    wide.log_metrics(&[
        sample("auc", 0.7, 1),
        sample("auc", 0.95, 2),
        sample("loss", 0.3, 1),
    ])
    .expect("the metrics queue");
    wide.set_label("team", "ads").expect("the label queues");

    // Its child scores once; the active trial has one sample
    // and is still running.
    let start = StartRun::builder("ranking")
        .run_name("child")
        .parent(wide_id.clone())
        .build()
        .expect("the start is valid");
    let child = experiments.start_run(start).await.expect("the Run starts");
    let child_id = child.run_id().clone();
    child
        .log_metric(sample("auc", 0.2, 1))
        .expect("the metric queues");
    child.end(RunStatus::Failed).await.expect("the Run ends");
    wide.end(RunStatus::Finished).await.expect("the Run ends");
    let active = trial(&experiments, "ranking", "active").await;
    let active_id = active.run_id().clone();
    active
        .log_metric(sample("auc", 0.4, 1))
        .expect("the metric queues");

    let wide_record = read_until(&experiments, &wide_id, |record| {
        record.summary.status == RunStatus::Finished
            && record.summary.parameters.len() == parameters.len()
            && record.cards.len() == 3
            && record.summary.metrics.len() == 2
    })
    .await;
    read_until(&experiments, &child_id, |record| {
        record.summary.status == RunStatus::Failed && !record.summary.metrics.is_empty()
    })
    .await;
    read_until(&experiments, &active_id, |record| {
        !record.summary.metrics.is_empty()
    })
    .await;

    // Every parameter reads back with the type it was fixed with, and the
    // latest label replaced the first.
    assert_eq!(
        wide_record.summary.parameters,
        parameters
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect()
    );
    assert_eq!(
        serde_json::to_value(&wide_record.summary.labels).expect("labels encode"),
        serde_json::json!({"team": "ads"})
    );

    let all = || RunQuery {
        experiment: Some(ExperimentSelector::Exact(experiment.clone())),
        sort: Some(RunSort::StartedAt {
            direction: SortDirection::Asc,
        }),
        ..RunQuery::default()
    };
    let auc = |op: Comparison, value: f64| MetricPredicate {
        name: "auc".to_owned(),
        op,
        value,
    };
    let none = Vec::<String>::new();
    // The questions asked before and again after publication.
    let answers = async || {
        let mut answers = Vec::new();

        // Each comparison reads a trial's latest value of the series, and
        // every comparison must hold of it.
        for (predicates, expected) in [
            (vec![auc(Comparison::Gt, 0.9)], vec!["wide"]),
            (vec![auc(Comparison::Lt, 0.65)], vec!["child", "active"]),
            (
                vec![auc(Comparison::Gt, 0.9), auc(Comparison::Lt, 0.65)],
                vec![],
            ),
            (
                vec![auc(Comparison::Gt, 0.7), auc(Comparison::Le, 0.95)],
                vec!["wide"],
            ),
            (vec![auc(Comparison::Eq, 0.95)], vec!["wide"]),
            (vec![auc(Comparison::Eq, 0.9)], vec![]),
            (vec![auc(Comparison::Ne, 0.95)], vec!["child", "active"]),
            (vec![auc(Comparison::Lt, 0.2)], vec![]),
            (vec![auc(Comparison::Ge, 0.4)], vec!["wide", "active"]),
        ] {
            let query = RunQuery {
                metrics: predicates.clone(),
                ..all()
            };
            let selected = found(&experiments, query).await;
            assert_eq!(selected, expected, "{predicates:?}");
            answers.push(selected);
        }
        // A trial without the metric satisfies no comparison of it.
        let unscored = RunQuery {
            metrics: vec![MetricPredicate {
                name: "loss".to_owned(),
                op: Comparison::Ne,
                value: 5.0,
            }],
            ..all()
        };
        assert_eq!(found(&experiments, unscored).await, ["wide"]);

        // A parameter matches by type and value.
        for (name, value) in &parameters {
            let fixed = RunQuery {
                parameters: [((*name).to_owned(), value.clone())].into(),
                ..all()
            };
            assert_eq!(found(&experiments, fixed).await, ["wide"], "{name}");
        }
        for (name, other) in [
            ("max_depth", ParameterValue::Float(4.0)),
            ("max_depth", ParameterValue::Str("4".to_owned())),
            ("rate", ParameterValue::Float(0.2)),
            (
                "layers",
                ParameterValue::Json(serde_json::json!({"units": [64], "dropout": 0.5})),
            ),
        ] {
            let fixed = RunQuery {
                parameters: [(name.to_owned(), other.clone())].into(),
                ..all()
            };
            assert_eq!(found(&experiments, fixed).await, none, "{name} {other:?}");
        }
        // The same structure written in another key order is the same value.
        let reordered = RunQuery {
            parameters: [(
                "layers".to_owned(),
                ParameterValue::Json(serde_json::json!({"dropout": 0.5, "units": [64, 32]})),
            )]
            .into(),
            ..all()
        };
        assert_eq!(found(&experiments, reordered).await, ["wide"]);

        // The latest labels select; the replaced one does not.
        let labelled = |team: &str| RunQuery {
            labels: serde_json::from_value(serde_json::json!({"team": team}))
                .expect("a valid label"),
            ..all()
        };
        assert_eq!(found(&experiments, labelled("ads")).await, ["wide"]);
        assert_eq!(found(&experiments, labelled("search")).await, none);

        // A child is found by its parent, a status by itself.
        let children = RunQuery {
            parent_run_id: Some(wide_id.clone()),
            ..all()
        };
        assert_eq!(found(&experiments, children).await, ["child"]);
        let failed = RunQuery {
            statuses: vec![RunStatus::Failed, RunStatus::Killed],
            ..all()
        };
        assert_eq!(found(&experiments, failed).await, ["child"]);

        // A card link is matched by exact Card identity.
        let associated = |card: CardRef| RunQuery {
            cards: vec![CardFilter { card }],
            ..all()
        };
        assert_eq!(
            found(&experiments, associated(exact(&reranker))).await,
            vec!["wide"]
        );

        // Best is the requested direction of one series; a trial that never
        // scored in it comes last either way.
        let best = |direction: SortDirection| RunQuery {
            sort: Some(RunSort::Metric {
                name: "auc".to_owned(),
                direction,
            }),
            ..all()
        };
        let ascending = found(&experiments, best(SortDirection::Asc)).await;
        let descending = found(&experiments, best(SortDirection::Desc)).await;
        assert_eq!(ascending, ["child", "active", "wide"]);
        assert_eq!(descending, ["wide", "active", "child"]);

        // The running trial is found, and status filters select terminal Runs.
        let page = experiments
            .search_runs(&all())
            .await
            .expect("the search answers");
        let finished = experiments
            .search_runs(&RunQuery {
                statuses: vec![RunStatus::Finished, RunStatus::Failed],
                ..all()
            })
            .await
            .expect("the search answers");
        let names = |page: Page<wyrd_ai::experiments::RunSummary>| -> Vec<String> {
            page.items
                .into_iter()
                .filter_map(|run| run.run_name)
                .collect()
        };
        assert_eq!(names(page), ["wide", "child", "active"]);
        assert_eq!(names(finished), ["wide", "child"]);

        answers.push(ascending);
        answers.push(descending);
        answers.push(vec![
            serde_json::to_string(&experiments.get_run(&wide_id).await.expect("the Run reads"))
                .expect("the Run encodes"),
        ]);
        answers
    };

    // What the live rows answer is what the published rows answer.
    let live = answers().await;
    deployment
        .server()
        .flush_bifrost()
        .await
        .expect("the recorded rows publish");
    assert_eq!(answers().await, live);

    // A reference whose UID names another Card is no reference to either:
    // it selects nothing.
    let contradictory = CardRef {
        uid: ranker.uid.clone(),
        ..reranker.clone()
    };
    let by_card = |card: CardRef| RunQuery {
        cards: vec![CardFilter { card }],
        ..all()
    };
    assert_eq!(
        found(&experiments, by_card(reranker.clone())).await,
        ["wide"]
    );
    assert_eq!(found(&experiments, by_card(contradictory)).await, none);

    active.end(RunStatus::Killed).await.expect("the Run ends");
}

/// Every Run the pages of `query` return, `limit` at a time, in order.
///
/// # Panics
/// Panics when a page fails, or a page that is not the last is empty.
async fn every_page(experiments: &Experiments, query: &RunQuery, limit: u32) -> Vec<RunId> {
    let mut runs = Vec::new();
    let mut cursor = None;
    loop {
        let page = experiments
            .search_runs(&RunQuery {
                limit: Some(limit),
                cursor: cursor.take(),
                ..query.clone()
            })
            .await
            .expect("the page answers");
        assert!(
            !page.items.is_empty() || page.next_cursor.is_none(),
            "an empty page claims more Runs"
        );
        runs.extend(page.items.into_iter().map(|run| run.run_id));
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return runs,
        }
    }
}

/// Search `query` until it selects `count` Runs, and return them in order.
///
/// # Panics
/// Panics when the search never selects `count` Runs within [`VISIBLE`].
async fn found_until(experiments: &Experiments, query: &RunQuery, count: usize) -> Vec<RunId> {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let runs = every_page(experiments, query, 200).await;
        if runs.len() == count {
            return runs;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the search selects {} Runs, never {count}",
            runs.len()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// A scientist who has run more than a thousand trials of one Experiment
/// still finds the oldest one: by the parameter only it fixed, as the best
/// score, and as the latest to finish. Pages enumerate every trial exactly
/// once, and a trial whose recording is pending is left out before a page
/// is cut, not after.
///
/// # Panics
/// Panics when the oldest trial is not found or ranked, a page repeats or
/// skips a trial, or a pending trial takes a complete one's place.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn an_old_trial_is_found_among_a_thousand_newer_ones() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);

    // The oldest trial is the only one with this depth and has the best
    // complete score. It keeps training while a thousand others come and go.
    let veteran = trial(&experiments, "sweep", "veteran").await;
    let veteran_id = veteran.run_id().clone();
    let experiment = veteran.experiment_ref().clone();
    veteran
        .log_parameter(Parameter::new("max_depth", 99_i64).expect("valid"))
        .expect("the parameter queues");
    veteran
        .log_metric(sample("auc", 0.99, 1))
        .expect("the metric queues");

    let mut newer = tokio::task::JoinSet::new();
    for chunk in 0..20 {
        for position in 0..50 {
            let experiments = experiments.clone();
            newer.spawn(async move {
                let name = format!("trial-{chunk}-{position}");
                let run = trial(&experiments, "sweep", &name).await;
                run.log_parameter(Parameter::new("max_depth", 4_i64).expect("valid"))
                    .expect("the parameter queues");
                run.log_metric(sample("auc", 0.5, 1))
                    .expect("the metric queues");
                run.end(RunStatus::Finished)
                    .await
                    .expect("the Run ends")
                    .run_id
            });
        }
        // One chunk of trials at a time, as a sweep runs them.
        while newer.len() > 50 {
            newer.join_next().await.expect("a trial").expect("it ends");
        }
    }
    while let Some(ended) = newer.join_next().await {
        ended.expect("the trial ends");
    }

    // The newest trial scores higher still but is running: pending.
    let unfinished = trial(&experiments, "sweep", "unfinished").await;
    let unfinished_id = unfinished.run_id().clone();
    unfinished
        .log_metric(sample("auc", 1.0, 1))
        .expect("the metric queues");
    veteran
        .end(RunStatus::Finished)
        .await
        .expect("the Run ends");

    let all = RunQuery {
        experiment: Some(ExperimentSelector::Exact(experiment)),
        ..RunQuery::default()
    };
    let complete = RunQuery {
        statuses: vec![RunStatus::Finished],
        ..all.clone()
    };
    let best = RunSort::Metric {
        name: "auc".to_owned(),
        direction: SortDirection::Desc,
    };

    // Every trial becomes visible: 1,001 complete and one pending.
    let finished = found_until(&experiments, &complete, 1_001).await;
    let recorded = found_until(
        &experiments,
        &RunQuery {
            sort: Some(best.clone()),
            metrics: vec![MetricPredicate {
                name: "auc".to_owned(),
                op: Comparison::Gt,
                value: 0.0,
            }],
            ..all.clone()
        },
        1_002,
    )
    .await;

    // Pages enumerate every trial once.
    let distinct = |runs: &[RunId]| {
        runs.iter()
            .map(RunId::as_str)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    assert_eq!(distinct(&finished), 1_001);
    assert_eq!(distinct(&recorded), 1_002);
    assert!(!finished.contains(&unfinished_id));

    // The oldest trial is the latest to finish, the best complete score,
    // and the only one with its depth.
    assert_eq!(finished.first(), Some(&veteran_id));
    assert_eq!(recorded[..2], [unfinished_id.clone(), veteran_id.clone()]);
    let first = async |query: RunQuery| {
        let page = experiments
            .search_runs(&RunQuery {
                limit: Some(1),
                ..query
            })
            .await
            .expect("the search answers");
        (
            page.items.into_iter().map(|run| run.run_id).next(),
            page.next_cursor.is_some(),
        )
    };
    // The pending best is left out before the page is cut: the page of one
    // holds the best complete trial and more follow.
    assert_eq!(
        first(RunQuery {
            sort: Some(best.clone()),
            ..complete.clone()
        })
        .await,
        (Some(veteran_id.clone()), true)
    );
    assert_eq!(
        first(RunQuery {
            sort: Some(best),
            ..all.clone()
        })
        .await,
        (Some(unfinished_id), true)
    );
    assert_eq!(
        first(RunQuery {
            parameters: [("max_depth".to_owned(), ParameterValue::Int(99))].into(),
            ..all
        })
        .await,
        (Some(veteran_id), false)
    );

    unfinished
        .end(RunStatus::Killed)
        .await
        .expect("the Run ends");
}

/// A search by Experiment name continues in the version it began with: a
/// version published between pages changes what a fresh search selects,
/// never what a cursor continues. Trials with the same score page in one
/// stable order, each exactly once.
///
/// # Panics
/// Panics when a continued page leaves the first version, repeats or skips
/// a trial, or a fresh search does not select the new version.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_named_search_continues_the_version_it_began_with() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let cards = deployment.cards().await;
    let complete = |record: &RunRecord| {
        record.summary.status == RunStatus::Finished && !record.summary.metrics.is_empty()
    };
    let scored = async |run_name: &str| {
        let run = trial(&experiments, "paging", run_name).await;
        run.log_metric(sample("auc", 0.5, 1))
            .expect("the metric queues");
        let ended = run.end(RunStatus::Finished).await.expect("the Run ends");
        read_until(&experiments, &ended.run_id, complete)
            .await
            .summary
    };

    // Three trials of the first version tie on their score.
    let mut first_version = Vec::new();
    for run_name in ["one", "two", "three"] {
        first_version.push(scored(run_name).await);
    }
    let original = first_version[0].experiment_ref.clone();
    let mut expected: Vec<RunId> = first_version.iter().map(|run| run.run_id.clone()).collect();
    expected.sort_by(|left, right| left.as_str().cmp(right.as_str()));

    let by_name = || RunQuery {
        experiment: Some(ExperimentSelector::Name(original.name.clone())),
        sort: Some(RunSort::Metric {
            name: "auc".to_owned(),
            direction: SortDirection::Desc,
        }),
        limit: Some(1),
        ..RunQuery::default()
    };
    let page = experiments
        .search_runs(&by_name())
        .await
        .expect("the page answers");
    let mut paged: Vec<RunId> = page.items.iter().map(|run| run.run_id.clone()).collect();
    let mut cursor = page.next_cursor;
    assert!(cursor.is_some(), "more trials follow the first");

    // A second version is published and gets a trial of its own.
    let published = cards
        .declare(Experiment::new("paging", None).description("Second protocol"))
        .await
        .expect("a second version declares")
        .root;
    assert_ne!(published.version, original.version);
    let fresh = scored("fresh").await;
    assert_eq!(fresh.experiment_ref, published);

    // The cursor continues the first version to its end.
    while let Some(next) = cursor.take() {
        let page = experiments
            .search_runs(&RunQuery {
                cursor: Some(next),
                ..by_name()
            })
            .await
            .expect("the page answers");
        paged.extend(page.items.into_iter().map(|run| {
            assert_eq!(run.experiment_ref, original);
            run.run_id
        }));
        cursor = page.next_cursor;
    }
    assert_eq!(paged, expected);

    // A fresh search by the same name selects the new version.
    let selected = experiments
        .search_runs(&by_name())
        .await
        .expect("the search answers");
    assert_eq!(
        selected
            .items
            .iter()
            .map(|run| &run.run_id)
            .collect::<Vec<_>>(),
        [&fresh.run_id]
    );
    assert_eq!(selected.next_cursor, None);
}

/// The current revision of a Run as `bifrost.experiments.runs` holds it.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct RecordedRevision {
    /// The `experiment_card_uid` column.
    experiment_card_uid: String,
    /// The `experiment_name` column.
    experiment_name: String,
    /// The `experiment_version` column.
    experiment_version: String,
    /// The `status` column.
    status: String,
    /// The `source_repository_uid` column.
    source_repository_uid: Option<String>,
    /// The `source_repository_name` column.
    source_repository_name: Option<String>,
    /// The `source_repository_version` column.
    source_repository_version: Option<String>,
}

/// One metric observation joined to its current Run revision.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Joined {
    /// The `experiment_name` column.
    experiment_name: String,
    /// The `name` column.
    name: String,
    /// The `value` column.
    value: f64,
    /// The `step` column.
    step: i64,
}

/// One linked Card as `bifrost.experiments.run_cards` holds it.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Associated {
    /// The `card_uid` column.
    #[serde(rename = "card_uid")]
    uid: String,
    /// The `card_kind` column.
    #[serde(rename = "card_kind")]
    kind: String,
    /// The `card_name` column.
    #[serde(rename = "card_name")]
    name: String,
    /// The `card_version` column.
    #[serde(rename = "card_version")]
    version: String,
}

/// One hardware measurement as `bifrost.experiments.hardware` holds it.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Sampled {
    /// The `experiment_card_uid` column.
    experiment_card_uid: String,
    /// The `name` column.
    name: String,
    /// The `value` column.
    value: f64,
}

/// One recorded fact of the revised tracking tables, read back through the
/// public Bifrost query API.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct RecordedParameter {
    /// Parameter name.
    name: String,
    /// The slot discriminator.
    value_type: String,
    /// The integer slot.
    value_int: Option<i64>,
    /// The float slot.
    value_float: Option<f64>,
    /// The text slot.
    value_string: Option<String>,
    /// The boolean slot.
    value_bool: Option<bool>,
    /// The JSON slot rendered as JSON text.
    value_json: Option<String>,
}

/// A finished trial's facts are readable directly in the five tracking
/// tables: Run revisions carry readable Experiment and source identities,
/// parameters keep native typed slots without losing an Int64 or a JSON
/// null, metrics are Run/name observations without Model/Data context, and
/// associations carry readable exact Card identities; every child joins its
/// Run on the Experiment and Run identity.
///
/// # Panics
/// Panics when a table, column, value or join differs from the agreed shape.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn revised_tracking_facts_read_back_through_bifrost() {
    let (_mock, deployment, repository) = with_repository().await;
    let experiments = tracking(&deployment);
    let cards = Cards::connect_with(&deployment.admin())
        .await
        .expect("handle connects");
    let model = model(&cards, "churn-model").await;
    let data = data(&cards, "churn-data").await;
    let run = experiments
        .start_run(
            StartRun::builder("churn_prediction")
                .run_name("typed")
                .source(ExperimentSource {
                    repository: Some(repository.clone()),
                    commit: Some("abc123".to_owned()),
                    uri: None,
                    dirty: Some(false),
                })
                .build()
                .expect("valid"),
        )
        .await
        .expect("the Run starts");
    let run_id = run.run_id().clone();
    let experiment = run.experiment_ref().clone();
    run.log_parameters(&[
        Parameter::new("seed", i64::MAX).expect("valid"),
        Parameter::new("rate", 0.25_f64).expect("valid"),
        Parameter::new("optimizer", "adam").expect("valid"),
        Parameter::new("shuffle", true).expect("valid"),
        Parameter::new("layers", serde_json::json!({"sizes": [8, 4]})).expect("valid"),
        Parameter::new("nothing", serde_json::Value::Null).expect("valid"),
    ])
    .expect("the parameters queue");
    run.log_card(model.clone()).await.expect("the Model queues");
    run.log_card(data.clone()).await.expect("the Data queues");
    run.log_metrics(&[
        Metric::new("val_auc", 0.8)
            .and_then(|metric| metric.with_step(1))
            .expect("valid"),
        Metric::new("val_auc", 0.9)
            .and_then(|metric| metric.with_step(2))
            .expect("valid"),
    ])
    .expect("the metrics queue");
    // Hardware samples are their own facts, never metric observations.
    let sampled_at = chrono::Utc::now();
    let measurement = |name: &str, value: f64| HardwareMeasurement {
        name: name.to_owned(),
        value,
        observed_at: sampled_at,
    };
    let mut sampled: RecordRunRequest =
        serde_json::from_value(serde_json::json!({ "idempotency_key": run_id }))
            .expect("a retry identity");
    sampled.hardware_measurements = vec![
        measurement("cpu.utilization", 0.5),
        measurement("cpu.utilization.core-0", 0.75),
    ];
    experiments
        .record(&run_id, &sampled)
        .await
        .expect("the hardware samples are accepted");
    run.end(RunStatus::Finished).await.expect("the Run ends");
    let record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished
            && record.summary.parameters.len() == 6
            && !record.summary.metrics.is_empty()
            && record.cards.len() == 2
            && !record.hardware.measurements.is_empty()
    })
    .await;
    assert_eq!(
        record
            .summary
            .metrics
            .iter()
            .map(|point| point.name.as_str())
            .collect::<Vec<_>>(),
        ["val_auc"],
        "hardware is not a metric series"
    );
    let cpu = experiments
        .get_metric_history(&run_id, "cpu.utilization", &MetricHistoryQuery::default())
        .await
        .expect("the metric history reads");
    assert!(cpu.items.is_empty(), "{:?}", cpu.items);

    let bifrost = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let id = [QueryParam::String(run_id.to_string())];

    let revisions: Vec<RecordedRevision> = bifrost
        .sql_as(
            "SELECT experiment_card_uid, experiment_name, experiment_version, status, \
                    source_repository_uid, source_repository_name, source_repository_version \
               FROM bifrost.experiments.runs WHERE run_id = $1 ORDER BY run_sequence DESC LIMIT 1",
            &id,
        )
        .await
        .expect("the Run revisions read");
    let uid = experiment
        .uid
        .as_ref()
        .expect("an exact Experiment")
        .to_string();
    assert_eq!(
        revisions,
        [RecordedRevision {
            experiment_card_uid: uid.clone(),
            experiment_name: experiment.name.to_string(),
            experiment_version: experiment.version.to_string(),
            status: "finished".to_owned(),
            source_repository_uid: repository.uid.as_ref().map(ToString::to_string),
            source_repository_name: Some(repository.name.to_string()),
            source_repository_version: Some(repository.version.to_string()),
        }]
    );

    let parameters: Vec<RecordedParameter> = bifrost
        .sql_as(
            "SELECT name, value_type, value_int, value_float, value_string, value_bool, \
                    to_json(value_json) AS value_json \
               FROM bifrost.experiments.parameters WHERE run_id = $1 ORDER BY name",
            &id,
        )
        .await
        .expect("the parameters read");
    let typed = |name: &str, value_type: &str| RecordedParameter {
        name: name.to_owned(),
        value_type: value_type.to_owned(),
        value_int: None,
        value_float: None,
        value_string: None,
        value_bool: None,
        value_json: None,
    };
    assert_eq!(
        parameters,
        [
            RecordedParameter {
                value_json: Some(r#"{"sizes":[8,4]}"#.to_owned()),
                ..typed("layers", "json")
            },
            RecordedParameter {
                value_json: Some("null".to_owned()),
                ..typed("nothing", "json")
            },
            RecordedParameter {
                value_string: Some("adam".to_owned()),
                ..typed("optimizer", "str")
            },
            RecordedParameter {
                value_float: Some(0.25),
                ..typed("rate", "float")
            },
            RecordedParameter {
                value_int: Some(i64::MAX),
                ..typed("seed", "int")
            },
            RecordedParameter {
                value_bool: Some(true),
                ..typed("shuffle", "bool")
            },
        ]
    );

    let joined: Vec<Joined> = bifrost
        .sql_as(
            "WITH current_runs AS (\
               SELECT experiment_card_uid, run_id, \
                      first_value(experiment_name ORDER BY run_sequence DESC) AS experiment_name \
                 FROM bifrost.experiments.runs WHERE run_id = $1 \
                GROUP BY experiment_card_uid, run_id) \
             SELECT r.experiment_name, m.name, m.value, m.step \
               FROM current_runs r JOIN bifrost.experiments.metrics m \
                 ON m.experiment_card_uid = r.experiment_card_uid AND m.run_id = r.run_id \
              ORDER BY m.step",
            &id,
        )
        .await
        .expect("metrics join their Run");
    assert_eq!(
        joined,
        [
            Joined {
                experiment_name: experiment.name.to_string(),
                name: "val_auc".to_owned(),
                value: 0.8,
                step: 1,
            },
            Joined {
                experiment_name: experiment.name.to_string(),
                name: "val_auc".to_owned(),
                value: 0.9,
                step: 2,
            },
        ]
    );
    let metric_columns = bifrost
        .sql(
            "SELECT * FROM bifrost.experiments.metrics WHERE run_id = $1",
            &id,
        )
        .await
        .expect("the metrics read")
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect::<Vec<_>>();
    for removed in ["model_card_uid", "data_card_uid", "producer_id", "unit"] {
        assert!(
            !metric_columns.iter().any(|column| column == removed),
            "{removed}"
        );
    }

    let associated: Vec<Associated> = bifrost
        .sql_as(
            "SELECT card_uid, card_kind, card_name, card_version \
               FROM bifrost.experiments.run_cards WHERE run_id = $1 ORDER BY card_kind",
            &id,
        )
        .await
        .expect("the run_cards read");
    let exact = |card: &CardRef| Associated {
        uid: card.uid.as_ref().expect("exact").to_string(),
        kind: card.kind.wire_name().to_owned(),
        name: card.name.to_string(),
        version: card.version.to_string(),
    };
    assert_eq!(associated, [exact(&data), exact(&model)]);
    let hardware: Vec<Sampled> = bifrost
        .sql_as(
            "SELECT experiment_card_uid, name, value \
               FROM bifrost.experiments.hardware WHERE run_id = $1 ORDER BY record_ordinal",
            &id,
        )
        .await
        .expect("the hardware table reads");
    let sample = |name: &str, value: f64| Sampled {
        experiment_card_uid: uid.clone(),
        name: name.to_owned(),
        value,
    };
    assert_eq!(
        hardware,
        [
            sample("cpu.utilization", 0.5),
            sample("cpu.utilization.core-0", 0.75)
        ]
    );
    deployment.shutdown().await;
}

/// One Run's latest value of a metric, as direct SQL over the tracking
/// tables reads it.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct LatestValue {
    /// The Run's name.
    run_name: String,
    /// The latest value of the series.
    value: f64,
}

/// One Run's row of a side-by-side comparison.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Compared {
    /// The Run's name.
    run_name: String,
    /// The Run's fixed `depth`.
    depth: Option<i64>,
    /// The Run's latest `auc`.
    auc: Option<f64>,
    /// How many `auc` observations the Run recorded.
    observations: i64,
    /// How many Cards the Run associated.
    associations: i64,
}

/// One Run named by a direct SQL answer.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Named {
    /// The Run's name.
    run_name: String,
}

/// One recorded Experiment and the Runs it holds.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Discovered {
    /// The Experiment's name.
    experiment_name: String,
    /// Its recorded Runs.
    runs: i64,
}

/// The current revision of every Run, as a direct SQL source.
const CURRENT_RUNS: &str = "current_runs AS (\
    SELECT experiment_card_uid, run_id, \
           first_value(experiment_name ORDER BY run_sequence DESC) AS experiment_name, \
           first_value(run_name ORDER BY run_sequence DESC) AS run_name \
      FROM bifrost.experiments.runs GROUP BY experiment_card_uid, run_id)";

/// The latest `auc` of every Run, as a direct SQL source.
const LATEST_AUC: &str = "latest_auc AS (\
    SELECT experiment_card_uid, run_id, \
           first_value(value ORDER BY step DESC, observed_at DESC, run_sequence DESC, \
                       record_ordinal DESC) AS value, \
           count(*) AS observations \
      FROM bifrost.experiments.metrics WHERE name = 'auc' \
     GROUP BY experiment_card_uid, run_id)";

/// A scientist asks the six relational questions of recorded trials, both
/// through tracking search and through direct bound SQL over the tracking
/// tables: which Experiments were recorded, which Runs one holds, which Runs
/// a metric or a parameter selects, how chosen Runs compare, and the top Runs
/// by an explicitly directed metric. Both answers agree; a Run without the
/// metric satisfies no comparison and sorts last; joining a Run's children
/// neither multiplies its observations nor mixes two Runs.
///
/// # Panics
/// Panics when an answer differs between search and SQL or from what the
/// trials recorded.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn relational_questions_agree_between_search_and_sql() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let cards = deployment.cards().await;
    let ranker = model(&cards, "ranker").await;
    let scored = |run: &ExperimentRun, samples: &[(f64, i64)]| {
        for (value, step) in samples {
            run.log_metric(sample("auc", *value, *step))
                .expect("the metric queues");
        }
    };
    let depth = |run: &ExperimentRun, depth: i64| {
        run.log_parameter(Parameter::new("depth", depth).expect("valid"))
            .expect("the parameter queues");
    };

    // Ranking: wide improves to 0.9 and produced the ranker; its child
    // scores 0.8; bare never scores. Churn's only trial scores 0.95.
    let wide = trial(&experiments, "ranking", "wide").await;
    depth(&wide, 4);
    scored(&wide, &[(0.7, 1), (0.9, 2)]);
    wide.log_card(ranker.clone())
        .await
        .expect("the card link queues");
    let start = StartRun::builder("ranking")
        .run_name("child")
        .parent(wide.run_id().clone())
        .build()
        .expect("the start is valid");
    let child = experiments.start_run(start).await.expect("the Run starts");
    depth(&child, 8);
    scored(&child, &[(0.8, 1)]);
    let bare = trial(&experiments, "ranking", "bare").await;
    depth(&bare, 4);
    let churn = trial(&experiments, "churn", "only").await;
    depth(&churn, 4);
    scored(&churn, &[(0.95, 1)]);
    let mut ids = Vec::new();
    for run in [wide, child, bare, churn] {
        ids.push(run.run_id().clone());
        run.end(RunStatus::Finished).await.expect("the Run ends");
    }
    for (index, id) in ids.iter().enumerate() {
        read_until(&experiments, id, |record| {
            record.summary.status == RunStatus::Finished
                && record.summary.parameters.contains_key("depth")
                && (index != 0 || (!record.cards.is_empty() && !record.summary.metrics.is_empty()))
                && (index == 2 || !record.summary.metrics.is_empty())
        })
        .await;
    }
    let bifrost = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let text = |value: &str| QueryParam::String(value.to_owned());
    let named =
        |names: &[&str]| -> Vec<String> { names.iter().map(|&name| name.to_owned()).collect() };

    // 1. Which Experiments were recorded, and how many Runs each holds.
    let discovered: Vec<Discovered> = bifrost
        .sql_as(
            &format!(
                "WITH {CURRENT_RUNS} SELECT experiment_name, count(*) AS runs FROM current_runs \
                 GROUP BY experiment_name ORDER BY experiment_name"
            ),
            &[],
        )
        .await
        .expect("the Experiments read");
    let discovery = |name: &str, runs| Discovered {
        experiment_name: name.to_owned(),
        runs,
    };
    assert_eq!(discovered, [discovery("churn", 1), discovery("ranking", 3)]);

    // 2. Which Runs one Experiment holds.
    let in_ranking = RunQuery {
        experiment: Some(ExperimentSelector::Name("ranking".parse().expect("a name"))),
        sort: Some(RunSort::StartedAt {
            direction: SortDirection::Asc,
        }),
        ..RunQuery::default()
    };
    let names =
        |rows: Vec<Named>| -> Vec<String> { rows.into_iter().map(|row| row.run_name).collect() };
    let held: Vec<Named> = bifrost
        .sql_as(
            &format!(
                "WITH {CURRENT_RUNS} SELECT run_name FROM current_runs \
                 WHERE experiment_name = $1 ORDER BY run_name"
            ),
            &[text("ranking")],
        )
        .await
        .expect("the Runs read");
    let mut searched = found(&experiments, in_ranking.clone()).await;
    searched.sort();
    assert_eq!(names(held), searched);
    assert_eq!(searched, named(&["bare", "child", "wide"]));

    // 3. Which Runs a metric comparison selects: the latest value decides,
    // and a Run without the metric satisfies no comparison.
    let selected: Vec<LatestValue> = bifrost
        .sql_as(
            &format!(
                "WITH {CURRENT_RUNS}, {LATEST_AUC} SELECT r.run_name, m.value \
                   FROM current_runs r JOIN latest_auc m \
                     ON m.experiment_card_uid = r.experiment_card_uid AND m.run_id = r.run_id \
                  WHERE r.experiment_name = $1 AND m.value > $2 ORDER BY r.run_name"
            ),
            &[text("ranking"), QueryParam::Float(0.75)],
        )
        .await
        .expect("the metric selection reads");
    let latest = |run_name: &str, value| LatestValue {
        run_name: run_name.to_owned(),
        value,
    };
    assert_eq!(selected, [latest("child", 0.8), latest("wide", 0.9)]);
    let mut compared = found(
        &experiments,
        RunQuery {
            metrics: vec![MetricPredicate {
                name: "auc".to_owned(),
                op: Comparison::Gt,
                value: 0.75,
            }],
            ..in_ranking.clone()
        },
    )
    .await;
    compared.sort();
    assert_eq!(compared, named(&["child", "wide"]));
    let unscored = found(
        &experiments,
        RunQuery {
            metrics: vec![MetricPredicate {
                name: "auc".to_owned(),
                op: Comparison::Ne,
                value: 5.0,
            }],
            ..in_ranking.clone()
        },
    )
    .await;
    assert!(!unscored.contains(&"bare".to_owned()), "{unscored:?}");

    // 4. Which Runs a parameter selects, by type and value.
    let fixed: Vec<Named> = bifrost
        .sql_as(
            &format!(
                "WITH {CURRENT_RUNS} SELECT r.run_name FROM current_runs r \
                  WHERE r.experiment_name = $1 AND EXISTS (\
                    SELECT 1 FROM bifrost.experiments.parameters p \
                     WHERE p.experiment_card_uid = r.experiment_card_uid \
                       AND p.run_id = r.run_id AND p.name = $2 \
                       AND p.value_type = 'int' AND p.value_int = $3) \
                  ORDER BY r.run_name"
            ),
            &[text("ranking"), text("depth"), QueryParam::Int(4)],
        )
        .await
        .expect("the parameter selection reads");
    let mut by_parameter = found(
        &experiments,
        RunQuery {
            parameters: [("depth".to_owned(), ParameterValue::Int(4))].into(),
            ..in_ranking.clone()
        },
    )
    .await;
    by_parameter.sort();
    assert_eq!(names(fixed), by_parameter);
    assert_eq!(by_parameter, named(&["bare", "wide"]));

    // 5. How chosen Runs compare, side by side: one row per Run, its own
    // observations and associations counted once.
    let side_by_side: Vec<Compared> = bifrost
        .sql_as(
            &format!(
                "WITH {CURRENT_RUNS}, {LATEST_AUC}, \
                  depths AS (SELECT experiment_card_uid, run_id, value_int AS depth \
                               FROM bifrost.experiments.parameters WHERE name = 'depth'), \
                  cards AS (SELECT experiment_card_uid, run_id, count(*) AS associations \
                              FROM bifrost.experiments.run_cards \
                             GROUP BY experiment_card_uid, run_id) \
                 SELECT r.run_name, d.depth, m.value AS auc, \
                        coalesce(m.observations, 0) AS observations, \
                        coalesce(c.associations, 0) AS associations \
                   FROM current_runs r \
                   LEFT JOIN depths d ON d.experiment_card_uid = r.experiment_card_uid \
                    AND d.run_id = r.run_id \
                   LEFT JOIN latest_auc m ON m.experiment_card_uid = r.experiment_card_uid \
                    AND m.run_id = r.run_id \
                   LEFT JOIN cards c ON c.experiment_card_uid = r.experiment_card_uid \
                    AND c.run_id = r.run_id \
                  WHERE r.run_id IN ($1, $2, $3) ORDER BY r.run_name"
            ),
            &[ids[0].to_string(), ids[1].to_string(), ids[2].to_string()].map(QueryParam::String),
        )
        .await
        .expect("the comparison reads");
    let row = |run_name: &str, depth, auc, observations, associations| Compared {
        run_name: run_name.to_owned(),
        depth: Some(depth),
        auc,
        observations,
        associations,
    };
    assert_eq!(
        side_by_side,
        [
            row("bare", 4, None, 0, 0),
            row("child", 8, Some(0.8), 1, 0),
            row("wide", 4, Some(0.9), 2, 1),
        ]
    );
    for (id, expected) in ids.iter().zip([0.9, 0.8]) {
        let record = experiments.get_run(id).await.expect("the Run reads");
        assert_eq!(record.summary.metrics[0].value, expected);
    }

    // 6. The top Runs across every Experiment by an explicitly directed
    // metric; a Run without it comes last.
    let top: Vec<LatestValue> = bifrost
        .sql_as(
            &format!(
                "WITH {CURRENT_RUNS}, {LATEST_AUC} SELECT r.run_name, m.value \
                   FROM current_runs r JOIN latest_auc m \
                     ON m.experiment_card_uid = r.experiment_card_uid AND m.run_id = r.run_id \
                  ORDER BY m.value DESC, r.run_id LIMIT $1"
            ),
            &[QueryParam::Int(10)],
        )
        .await
        .expect("the top Runs read");
    assert_eq!(
        top,
        [
            latest("only", 0.95),
            latest("wide", 0.9),
            latest("child", 0.8)
        ]
    );
    let ranked = found(
        &experiments,
        RunQuery {
            sort: Some(RunSort::Metric {
                name: "auc".to_owned(),
                direction: SortDirection::Desc,
            }),
            limit: Some(10),
            ..RunQuery::default()
        },
    )
    .await;
    assert_eq!(ranked, named(&["only", "wide", "child", "bare"]));
    deployment.shutdown().await;
}

/// One hardware sample as the UI's bounded chart query pages it.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct ChartSample {
    /// Observation instant, as UTC microseconds: the exact keyset key.
    observed_micros: i64,
    /// Measured value.
    value: f64,
    /// Accepted sequence, the second keyset key.
    run_sequence: i64,
    /// Position in the accepted batch, the third keyset key.
    record_ordinal: i64,
}

/// An instant `minutes` after `base`, at microsecond precision.
fn minutes_after(
    base: chrono::DateTime<chrono::Utc>,
    minutes: i64,
) -> chrono::DateTime<chrono::Utc> {
    base + chrono::Duration::minutes(minutes)
}

/// A scientist narrows trials by when they ran and when their metrics were
/// observed. Every bound is independent and half-open, lower inclusive and
/// upper exclusive at exact precision; an omitted bound adds nothing; a
/// reversed pair is refused. Observation bounds pick the latest value within
/// the interval for comparisons, sorting and returned summaries, while a Run
/// read keeps its lifetime latest; equal steps at one instant resolve by
/// accepted order. Pages continue exactly on time and metric keys, and a
/// cursor is refused for any other query. A metric's history pages within
/// observation bounds in an explicit order. Hardware samples page through
/// the public Bifrost query with their producer and resource dimensions,
/// and the Run read names the measurements without embedding any sample.
///
/// # Panics
/// Panics when a bound selects other Runs or observations than specified,
/// a page skips or repeats a key, or a refused query is accepted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn bounded_searches_page_exact_latest_values() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let base = chrono::DateTime::from_timestamp_micros(
        chrono::Utc::now().timestamp_micros() - 3 * 3_600_000_000 + 7,
    )
    .expect("a valid instant");
    let observed = |value: f64, step: i64, minutes: i64| {
        sample("auc", value, step).with_timestamp(minutes_after(base, minutes))
    };

    // early improves late; its two step-2 samples share one instant, so the
    // later accepted one is its latest. middle scores once; late never does
    // and is still running.
    let early = trial(&experiments, "cohort", "early").await;
    early
        .log_metrics(&[observed(0.5, 1, 0), observed(0.9, 2, 60)])
        .expect("the metrics queue");
    early
        .log_metric(observed(0.8, 2, 60))
        .expect("the metric queues");
    let middle = trial(&experiments, "cohort", "middle").await;
    middle
        .log_metric(observed(0.7, 1, 30))
        .expect("the metric queues");
    let late = trial(&experiments, "cohort", "late").await;
    let (early_id, middle_id, late_id) = (
        early.run_id().clone(),
        middle.run_id().clone(),
        late.run_id().clone(),
    );
    // Hardware samples with a gap between minutes 1 and 5.
    let measurement = |name: &str, value: f64, minutes: i64| HardwareMeasurement {
        name: name.to_owned(),
        value,
        observed_at: minutes_after(base, minutes),
    };
    let mut sampled: RecordRunRequest =
        serde_json::from_value(serde_json::json!({ "idempotency_key": early_id }))
            .expect("a retry identity");
    sampled.hardware_measurements = vec![
        measurement("cpu.utilization", 0.25, 0),
        measurement("cpu.utilization", 0.5, 1),
        measurement("cpu.utilization", 0.75, 1),
        measurement("cpu.utilization", 0.125, 5),
        measurement("memory.used", 0.5, 5),
    ];
    experiments
        .record(&early_id, &sampled)
        .await
        .expect("the hardware samples are accepted");
    early.end(RunStatus::Finished).await.expect("the Run ends");
    middle.end(RunStatus::Finished).await.expect("the Run ends");
    let early_record = read_until(&experiments, &early_id, |record| {
        record.summary.status == RunStatus::Finished
            && !record.summary.metrics.is_empty()
            && !record.hardware.measurements.is_empty()
    })
    .await;
    let middle_record = read_until(&experiments, &middle_id, |record| {
        record.summary.status == RunStatus::Finished && !record.summary.metrics.is_empty()
    })
    .await;
    let late_record = read_until(&experiments, &late_id, |_| true).await;

    let cohort = || RunQuery {
        experiment: Some(ExperimentSelector::Name("cohort".parse().expect("a name"))),
        sort: Some(RunSort::StartedAt {
            direction: SortDirection::Asc,
        }),
        ..RunQuery::default()
    };
    let named =
        |names: &[&str]| -> Vec<String> { names.iter().map(|&name| name.to_owned()).collect() };

    // Run bounds: lower inclusive, upper exclusive, each independent; a
    // running Run has no end to bound.
    let started = |from: Option<&RunRecord>, before: Option<&RunRecord>| RunQuery {
        started_from: from.map(|record| record.summary.started_at),
        started_before: before.map(|record| record.summary.started_at),
        ..cohort()
    };
    assert_eq!(
        found(
            &experiments,
            started(Some(&middle_record), Some(&late_record))
        )
        .await,
        named(&["middle"])
    );
    assert_eq!(
        found(&experiments, started(Some(&middle_record), None)).await,
        named(&["middle", "late"])
    );
    assert_eq!(
        found(&experiments, started(None, Some(&middle_record))).await,
        named(&["early"])
    );
    let ended_before = RunQuery {
        ended_before: middle_record.summary.ended_at,
        ..cohort()
    };
    assert_eq!(found(&experiments, ended_before).await, named(&["early"]));
    let ended_from = RunQuery {
        ended_from: early_record.summary.ended_at,
        ..cohort()
    };
    assert_eq!(
        found(&experiments, ended_from).await,
        named(&["early", "middle"])
    );
    let chosen = RunQuery {
        run_ids: vec![late_id.clone(), early_id.clone()],
        ..cohort()
    };
    assert_eq!(found(&experiments, chosen).await, named(&["early", "late"]));
    assert_eq!(
        found(&experiments, cohort()).await,
        named(&["early", "middle", "late"])
    );

    // A reversed or empty pair is refused, never answered as nothing.
    for reversed in [
        started(Some(&middle_record), Some(&middle_record)),
        started(Some(&late_record), Some(&early_record)),
        RunQuery {
            metric_observed_from: Some(minutes_after(base, 1)),
            metric_observed_before: Some(minutes_after(base, 1)),
            ..cohort()
        },
    ] {
        let refused = experiments
            .search_runs(&reversed)
            .await
            .expect_err("a reversed range is refused");
        assert_eq!(refused.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
    }

    // Observation bounds pick the latest within them: early's is 0.5 in
    // [0, 60) and 0.8, the later of its tied step-2 samples, for its lifetime.
    let auc = |op: Comparison, value: f64| MetricPredicate {
        name: "auc".to_owned(),
        op,
        value,
    };
    let within = |query: RunQuery| RunQuery {
        metric_observed_from: Some(base),
        metric_observed_before: Some(minutes_after(base, 60)),
        ..query
    };
    let above = |value: f64| RunQuery {
        metrics: vec![auc(Comparison::Gt, value)],
        ..cohort()
    };
    assert_eq!(
        found(&experiments, within(above(0.6))).await,
        named(&["middle"])
    );
    assert_eq!(
        found(&experiments, above(0.6)).await,
        named(&["early", "middle"])
    );
    let best = || RunQuery {
        sort: Some(RunSort::Metric {
            name: "auc".to_owned(),
            direction: SortDirection::Desc,
        }),
        ..cohort()
    };
    assert_eq!(
        found(&experiments, within(best())).await,
        named(&["middle", "early", "late"])
    );
    assert_eq!(
        found(&experiments, best()).await,
        named(&["early", "middle", "late"])
    );
    let summaries = experiments
        .search_runs(&within(RunQuery {
            run_ids: vec![early_id.clone()],
            ..cohort()
        }))
        .await
        .expect("the search answers");
    assert_eq!(summaries.items[0].metrics[0].value, 0.5);
    assert_eq!(early_record.summary.metrics[0].value, 0.8);

    // Pages continue exactly on time and metric keys, and a cursor is
    // refused for any other query.
    for query in [cohort(), within(best()), best()] {
        let mut paged = Vec::new();
        let mut cursor = None;
        loop {
            let page = experiments
                .search_runs(&RunQuery {
                    cursor: cursor.clone(),
                    limit: Some(1),
                    ..query.clone()
                })
                .await
                .expect("the page answers");
            paged.extend(page.items.into_iter().filter_map(|run| run.run_name));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(paged, found(&experiments, query.clone()).await, "{query:?}");
    }
    let first = experiments
        .search_runs(&RunQuery {
            limit: Some(1),
            ..cohort()
        })
        .await
        .expect("the page answers");
    let changed = experiments
        .search_runs(&RunQuery {
            limit: Some(1),
            cursor: first.next_cursor.clone(),
            ..started(Some(&early_record), None)
        })
        .await
        .expect_err("a cursor belongs to its query");
    assert_eq!(changed.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");

    // A metric history pages within observation bounds, in an explicit
    // order, and its cursor belongs to that order.
    let history = |query: MetricHistoryQuery| {
        let experiments = &experiments;
        let early_id = &early_id;
        async move {
            let mut values = Vec::new();
            let mut cursor = None;
            loop {
                let page = experiments
                    .get_metric_history(
                        early_id,
                        "auc",
                        &MetricHistoryQuery {
                            cursor: cursor.clone(),
                            limit: Some(1),
                            ..query.clone()
                        },
                    )
                    .await
                    .expect("the history reads");
                values.extend(page.items.iter().map(|point| point.value));
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break values;
                }
            }
        }
    };
    assert_eq!(
        history(MetricHistoryQuery::default()).await,
        [0.5, 0.9, 0.8]
    );
    let by_step = MetricHistoryQuery {
        order: Some(MetricHistoryOrder::Step),
        direction: Some(SortDirection::Desc),
        ..MetricHistoryQuery::default()
    };
    assert_eq!(history(by_step.clone()).await, [0.8, 0.9, 0.5]);
    let observed_late = MetricHistoryQuery {
        order: Some(MetricHistoryOrder::ObservedAt),
        observed_from: Some(minutes_after(base, 60)),
        ..MetricHistoryQuery::default()
    };
    assert_eq!(history(observed_late).await, [0.9, 0.8]);
    let observed_early = MetricHistoryQuery {
        observed_before: Some(minutes_after(base, 60)),
        ..MetricHistoryQuery::default()
    };
    assert_eq!(history(observed_early).await, [0.5]);
    let stepped = experiments
        .get_metric_history(
            &early_id,
            "auc",
            &MetricHistoryQuery {
                limit: Some(1),
                ..by_step
            },
        )
        .await
        .expect("the history reads");
    let reordered = experiments
        .get_metric_history(
            &early_id,
            "auc",
            &MetricHistoryQuery {
                limit: Some(1),
                cursor: stepped.next_cursor,
                ..MetricHistoryQuery::default()
            },
        )
        .await
        .expect_err("a history cursor belongs to its order");
    assert_eq!(reordered.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
    let reversed = experiments
        .get_metric_history(
            &early_id,
            "auc",
            &MetricHistoryQuery {
                observed_from: Some(minutes_after(base, 60)),
                observed_before: Some(base),
                ..MetricHistoryQuery::default()
            },
        )
        .await
        .expect_err("a reversed range is refused");
    assert_eq!(reversed.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");

    // Hardware pages through the public Bifrost query: exact keyset pages
    // keep each producer and resource, and the gap stays a gap. The Run
    // read names the measurements and embeds no sample.
    let bifrost = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let experiment_uid = early_record
        .summary
        .experiment_ref
        .uid
        .as_ref()
        .expect("an exact Experiment")
        .to_string();
    let mut charted: Vec<ChartSample> = Vec::new();
    let mut after = (i64::MIN, -1_i64, -1_i64);
    loop {
        let page: Vec<ChartSample> = bifrost
            .sql_as(
                "SELECT CAST(observed_at AS BIGINT) AS observed_micros, value, \
                        run_sequence, record_ordinal \
                   FROM bifrost.experiments.hardware \
                  WHERE experiment_card_uid = $1 AND run_id = $2 AND name = $3 \
                    AND CAST(observed_at AS BIGINT) >= $4 \
                    AND (CAST(observed_at AS BIGINT) > $5 \
                         OR (CAST(observed_at AS BIGINT) = $5 AND (run_sequence > $6 \
                             OR (run_sequence = $6 AND record_ordinal > $7)))) \
                  ORDER BY observed_at, run_sequence, record_ordinal LIMIT 2",
                &[
                    QueryParam::String(experiment_uid.clone()),
                    QueryParam::String(early_id.to_string()),
                    QueryParam::String("cpu.utilization".to_owned()),
                    QueryParam::Int(base.timestamp_micros()),
                    QueryParam::Int(after.0),
                    QueryParam::Int(after.1),
                    QueryParam::Int(after.2),
                ],
            )
            .await
            .expect("the hardware page reads");
        let Some(last) = page.last() else {
            break;
        };
        after = (last.observed_micros, last.run_sequence, last.record_ordinal);
        charted.extend(page);
    }
    let at = |minutes| minutes_after(base, minutes).timestamp_micros();
    assert_eq!(
        charted
            .iter()
            .map(|sample| (sample.observed_micros, sample.value))
            .collect::<Vec<_>>(),
        [(at(0), 0.25), (at(1), 0.5), (at(1), 0.75), (at(5), 0.125),]
    );
    assert_eq!(
        early_record.hardware.measurements,
        named(&["cpu.utilization", "memory.used"])
    );
    let encoded = serde_json::to_value(&early_record.hardware).expect("the record encodes");
    assert_eq!(
        encoded
            .as_object()
            .map(|fields| fields.keys().cloned().collect::<Vec<_>>()),
        Some(named(&["enabled", "measurements"]))
    );
    late.end(RunStatus::Killed).await.expect("the Run ends");
    deployment.shutdown().await;
}

/// A scientist searches with values that look like SQL. Quotes and query
/// text in a parameter or a metric name stay data: they match only
/// the Run that recorded exactly that text, never widen a search, and
/// omitting the filters keeps every Run. Another tenant that records a Run
/// of the same names finds none of the first tenant's Runs by search, id,
/// metric history or the public Bifrost query.
///
/// # Panics
/// Panics when a value containing SQL changes what a search selects, or
/// another tenant reads a Run that is not its own.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn quoted_values_stay_data_and_tenants_stay_apart() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let injected = "x' OR '1'='1";
    let note = "it's'; DROP TABLE bifrost.experiments.runs; --";
    let record = |run_name: &'static str, team: &'static str, note: &'static str| {
        let experiments = &experiments;
        async move {
            let start = StartRun::builder("quoted")
                .run_name(run_name)
                .label("team", team)
                .build()
                .expect("the start is valid");
            let run = experiments.start_run(start).await.expect("the Run starts");
            run.log_parameter(
                Parameter::new("note", ParameterValue::Str(note.to_owned())).expect("valid"),
            )
            .expect("the parameter queues");
            run.log_metric(sample("auc' OR name <> '", 0.9, 1))
                .expect("the metric queues");
            let run_id = run.run_id().clone();
            run.end(RunStatus::Finished).await.expect("the Run ends");
            run_id
        }
    };
    let plain_id = record("plain", "obrien", note).await;
    let decoy_id = record("decoy", "decoy", injected).await;
    for run_id in [&plain_id, &decoy_id] {
        read_until(&experiments, run_id, |record| {
            record.summary.status == RunStatus::Finished
                && record.summary.parameters.contains_key("note")
                && !record.summary.metrics.is_empty()
        })
        .await;
    }
    let quoted = || RunQuery {
        experiment: Some(ExperimentSelector::Name("quoted".parse().expect("a name"))),
        sort: Some(RunSort::StartedAt {
            direction: SortDirection::Asc,
        }),
        ..RunQuery::default()
    };
    let labelled = |team: &str| RunQuery {
        labels: serde_json::from_value(serde_json::json!({ "team": team })).expect("a label"),
        ..quoted()
    };
    let named =
        |names: &[&str]| -> Vec<String> { names.iter().map(|&name| name.to_owned()).collect() };

    // A label value cannot hold quotes: the query refuses one before it is sent.
    assert!(
        serde_json::from_value::<RunQuery>(serde_json::json!({ "labels": { "team": injected } }))
            .is_err()
    );
    assert_eq!(
        found(&experiments, labelled("obrien")).await,
        named(&["plain"])
    );
    let noted = |value: &str| RunQuery {
        parameters: [("note".to_owned(), ParameterValue::Str(value.to_owned()))].into(),
        ..quoted()
    };
    assert_eq!(found(&experiments, noted(note)).await, named(&["plain"]));
    assert_eq!(
        found(&experiments, noted(injected)).await,
        named(&["decoy"])
    );
    assert_eq!(found(&experiments, noted("it's")).await, named(&[]));
    assert_eq!(found(&experiments, noted("x")).await, named(&[]));
    let scored = |name: &str| RunQuery {
        metrics: vec![MetricPredicate {
            name: name.to_owned(),
            op: Comparison::Ge,
            value: 0.0,
        }],
        ..quoted()
    };
    assert_eq!(
        found(&experiments, scored("auc' OR name <> '")).await,
        named(&["plain", "decoy"])
    );
    assert_eq!(found(&experiments, scored("auc")).await, named(&[]));
    let history = experiments
        .get_metric_history(
            &plain_id,
            "auc' OR name <> '",
            &MetricHistoryQuery::default(),
        )
        .await
        .expect("the history reads");
    assert_eq!(history.items.len(), 1);
    assert_eq!(
        found(&experiments, quoted()).await,
        named(&["plain", "decoy"])
    );

    // Another tenant records Runs of the same names and still reads only
    // its own.
    let foreign_key = deployment.other_tenant_admin("other-lab").await;
    let foreign_client = deployment.client(&foreign_key);
    let foreign = Experiments::connect_with(&foreign_client)
        .await
        .expect("handle connects");
    let start = StartRun::builder("quoted")
        .run_name("plain")
        .label("team", "obrien")
        .build()
        .expect("the start is valid");
    let own = foreign.start_run(start).await.expect("the Run starts");
    own.log_metric(sample("auc' OR name <> '", 0.1, 1))
        .expect("the metric queues");
    let own_id = own.run_id().clone();
    own.end(RunStatus::Finished).await.expect("the Run ends");
    read_until(&foreign, &own_id, |record| {
        record.summary.status == RunStatus::Finished && !record.summary.metrics.is_empty()
    })
    .await;
    assert_eq!(found(&foreign, labelled("obrien")).await, named(&["plain"]));
    let chosen = RunQuery {
        run_ids: vec![plain_id.clone(), decoy_id.clone()],
        ..RunQuery::default()
    };
    assert_eq!(found(&foreign, chosen).await, named(&[]));
    for run_id in [&plain_id, &decoy_id] {
        let hidden = foreign
            .get_run(run_id)
            .await
            .expect_err("another tenant's Run is absent");
        assert_eq!(hidden.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");
        let hidden = foreign
            .get_metric_history(run_id, "auc' OR name <> '", &MetricHistoryQuery::default())
            .await
            .expect_err("another tenant's history is absent");
        assert_eq!(hidden.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");
    }
    let bifrost = Bifrost::connect_with(&foreign_client, BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    for table in ["runs", "metrics", "parameters"] {
        let rows: Vec<serde_json::Value> = bifrost
            .sql_as(
                &format!(
                    "SELECT run_id FROM bifrost.experiments.{table} WHERE run_id IN ($1, $2, $3)"
                ),
                &[
                    QueryParam::String(plain_id.to_string()),
                    QueryParam::String(decoy_id.to_string()),
                    QueryParam::String(own_id.to_string()),
                ],
            )
            .await
            .expect("the tenant's own tables read");
        assert!(
            rows.iter()
                .all(|row| row["run_id"] == serde_json::json!(own_id.to_string())),
            "{table}: {rows:?}"
        );
    }
    deployment.shutdown().await;
}

/// One row of a native table output, with the identity every row carries.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct OutputRow {
    label: String,
    score: f64,
    run_id: String,
    run_sequence: i64,
    experiment_card_uid: String,
    experiment_name: String,
    experiment_version: String,
}

/// Predictions with one label and score per row.
///
/// # Panics
/// Panics when the columns do not form a batch.
fn predictions(rows: &[(&str, f64)]) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("label", DataType::Utf8, false),
        Field::new("score", DataType::Float64, false),
    ]));
    let labels = StringArray::from_iter_values(rows.iter().map(|(label, _)| *label));
    let scores = Float64Array::from_iter_values(rows.iter().map(|(_, score)| *score));
    RecordBatch::try_new(schema, vec![Arc::new(labels), Arc::new(scores)])
        .expect("the columns form a batch")
}

/// The rows of `table` a Run appended, by label.
///
/// # Panics
/// Panics when the rows do not read.
async fn output_rows(bifrost: &Bifrost, table: &str, run_id: &RunId) -> Vec<OutputRow> {
    bifrost
        .sql_as(
            &format!(
                "SELECT label, score, run_id, run_sequence, experiment_card_uid, \
                        experiment_name, experiment_version \
                   FROM {table} WHERE run_id = $1 ORDER BY label"
            ),
            &[QueryParam::String(run_id.to_string())],
        )
        .await
        .expect("the output rows read")
}

/// A Run's native table output appends queryable rows to one registered
/// Bifrost table per Experiment name and output name, reused by every Run
/// and version, and the Run read discovers each output it bound.
///
/// # Panics
/// Panics when an output is not registered, stamped, reused or discovered
/// as recorded.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn table_outputs_append_to_one_destination_per_experiment_output() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let cards = deployment.cards().await;
    let bifrost = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let identity = [
        "experiment_card_uid",
        "experiment_name",
        "experiment_version",
        "run_id",
    ];

    // The first trial appends twice to one output and binds a typed empty one.
    let first = trial(&experiments, "scoring", "first").await;
    let experiment = first.experiment_ref().clone();
    let output = first
        .log_table("predictions", &predictions(&[("a", 0.1), ("b", 0.2)]), None)
        .await
        .expect("the first rows append");
    assert_eq!(output.name, "predictions");
    assert!(
        output.table_name.starts_with("bifrost.datasets."),
        "{output:?}"
    );
    assert!(
        !output
            .table_name
            .contains(experiment.version.to_string().as_str())
    );
    let again = first
        .log_table("predictions", &predictions(&[("c", 0.3)]), None)
        .await
        .expect("a second call appends");
    assert_eq!(again, output, "a repeated call reuses the destination");
    let layout = PhysicalLayoutWire {
        time_column: None,
        partition_by: Vec::new(),
        sort_keys: Vec::new(),
        bloom_columns: vec!["label".to_owned()],
    };
    let empty = first
        .log_table("rejected", &predictions(&[]), Some(layout))
        .await
        .expect("a typed empty output registers");
    assert_ne!(empty.table_name, output.table_name);
    let first_id = first.run_id().clone();
    first.end(RunStatus::Finished).await.expect("the Run ends");

    let _record = read_until(&experiments, &first_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;
    let artifacts = artifacts_until(&experiments, &first_id, |items| items.len() == 2).await;
    let mut discovered: Vec<(String, String, String)> = artifacts
        .into_iter()
        .filter_map(|artifact| match artifact {
            RunArtifact::Table {
                path,
                table_uid,
                table_name,
                ..
            } => Some((path, table_uid, table_name)),
            RunArtifact::File { .. } => None,
        })
        .collect();
    discovered.sort();
    assert_eq!(
        discovered,
        [
            (
                output.name.clone(),
                output.table_uid.clone(),
                output.table_name.clone()
            ),
            (
                empty.name.clone(),
                empty.table_uid.clone(),
                empty.table_name.clone()
            ),
        ]
    );

    // Its rows carry the inferred columns and the accepted Run identity.
    let rows = output_rows(&bifrost, &output.table_name, &first_id).await;
    let closed: Vec<Closed> = bifrost
        .sql_as(
            "SELECT max(closed_sequence) AS closed_sequence FROM bifrost.experiments.runs \
              WHERE run_id = $1",
            &[QueryParam::String(first_id.to_string())],
        )
        .await
        .expect("the terminal revision reads");
    let closed = closed[0].closed_sequence.expect("the Run closed");
    assert_eq!(
        rows.iter()
            .map(|row| (row.label.as_str(), row.score))
            .collect::<Vec<_>>(),
        [("a", 0.1), ("b", 0.2), ("c", 0.3)]
    );
    for row in &rows {
        assert_eq!(row.run_id, first_id.to_string());
        assert_eq!(
            row.experiment_card_uid,
            experiment.uid.as_ref().expect("exact").to_string()
        );
        assert_eq!(row.experiment_name, experiment.name.to_string());
        assert_eq!(row.experiment_version, experiment.version.to_string());
        assert!((1..=closed).contains(&row.run_sequence), "{row:?}");
    }

    // Another Run and a newly published version append to the same table.
    let second = trial(&experiments, "scoring", "second").await;
    let reused = second
        .log_table("predictions", &predictions(&[("d", 0.4)]), None)
        .await
        .expect("another Run appends");
    assert_eq!(reused, output);
    let second_id = second.run_id().clone();
    second.end(RunStatus::Finished).await.expect("the Run ends");
    let published = cards
        .declare(Experiment::new("scoring", None).description("Second protocol"))
        .await
        .expect("a second version declares")
        .root;
    assert_ne!(published.version, experiment.version);
    let third = trial(&experiments, "scoring", "third").await;
    assert_eq!(third.experiment_ref(), &published);
    let versioned = third
        .log_table("predictions", &predictions(&[("e", 0.5)]), None)
        .await
        .expect("the new version appends");
    assert_eq!(versioned, output, "no version-named destination");
    let third_id = third.run_id().clone();
    third.end(RunStatus::Finished).await.expect("the Run ends");
    let second_rows = output_rows(&bifrost, &output.table_name, &second_id).await;
    assert_eq!(
        second_rows
            .iter()
            .map(|row| (row.label.as_str(), row.experiment_version.as_str()))
            .collect::<Vec<_>>(),
        [("d", experiment.version.to_string().as_str())]
    );
    let third_rows = output_rows(&bifrost, &output.table_name, &third_id).await;
    assert_eq!(
        third_rows
            .iter()
            .map(|row| (row.label.as_str(), row.experiment_version.as_str()))
            .collect::<Vec<_>>(),
        [("e", published.version.to_string().as_str())]
    );

    // Each registered definition keeps the identity Blooms.
    for (table, extra) in [(&output, None), (&empty, Some("label"))] {
        let (namespace, name) = table
            .table_name
            .rsplit_once('.')
            .expect("a qualified table name");
        let described = bifrost
            .describe_table(namespace, name)
            .await
            .expect("the destination describes");
        assert_eq!(described.entry.table_uid, table.table_uid);
        let blooms = &described.physical_layout.bloom_columns;
        for column in identity.iter().copied().chain(extra) {
            assert!(blooms.iter().any(|bloom| bloom == column), "{blooms:?}");
        }
        assert!(
            !blooms.iter().any(|bloom| bloom == "run_sequence"),
            "{blooms:?}"
        );
    }

    // Another tenant's same-named output is its own table and its own rows.
    let foreign_client = deployment.client(&deployment.other_tenant_admin("other-lab").await);
    let foreign = Experiments::connect_with(&foreign_client)
        .await
        .expect("handle connects");
    let theirs = trial(&foreign, "scoring", "theirs").await;
    let their_output = theirs
        .log_table("predictions", &predictions(&[("z", 0.9)]), None)
        .await
        .expect("the other tenant appends");
    assert_ne!(their_output.table_uid, output.table_uid);
    let their_id = theirs.run_id().clone();
    theirs.end(RunStatus::Finished).await.expect("the Run ends");
    let foreign_bifrost = Bifrost::connect_with(&foreign_client, BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    for run_id in [&first_id, &second_id, &third_id] {
        let read = output_rows(&foreign_bifrost, &their_output.table_name, run_id).await;
        assert!(read.is_empty(), "{read:?}");
    }
    let their_rows = output_rows(&foreign_bifrost, &their_output.table_name, &their_id).await;
    assert_eq!(
        their_rows
            .iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>(),
        ["z"]
    );
    assert!(
        output_rows(&bifrost, &output.table_name, &their_id)
            .await
            .is_empty()
    );

    // Outputs are tables, not Cards or per-call metadata.
    let datasets: Vec<String> = bifrost
        .list_tables()
        .await
        .expect("the tables list")
        .into_iter()
        .filter(|entry| entry.namespace == "bifrost.datasets")
        .map(|entry| format!("{}.{}", entry.namespace, entry.name))
        .collect();
    let mut expected = vec![output.table_name.clone(), empty.table_name.clone()];
    expected.sort();
    let mut datasets = datasets;
    datasets.sort();
    assert_eq!(datasets, expected);
    for kind in [CardKind::Data, CardKind::Artifact] {
        let listed = cards
            .list(ListCardsRequest {
                kind: Some(kind),
                name: None,
                version_range: None,
                status: None,
                filter: None,
                include_prerelease: false,
                order: None,
                limit: None,
                cursor: None,
            })
            .await
            .expect("the Cards list");
        assert!(listed.items.is_empty(), "{:?}", listed.items);
    }
    deployment.shutdown().await;
}

/// The terminal sequence of a Run.
#[derive(Debug, serde::Deserialize)]
struct Closed {
    closed_sequence: Option<i64>,
}

/// A batch of the named columns.
///
/// # Panics
/// Panics when the columns do not form a batch.
fn columns(columns: Vec<(&str, ArrayRef)>) -> RecordBatch {
    RecordBatch::try_from_iter(columns).expect("the columns form a batch")
}

/// An output that cannot be stored, collides with a managed column or
/// conflicts with the registered definition is refused without a new
/// table or rows, and a refused batch leaves the Run recording.
///
/// # Panics
/// Panics when an incompatible output is accepted, forks a table or
/// inserts rows.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn incompatible_table_outputs_are_refused_without_forks() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let bifrost = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let layout = PhysicalLayoutWire {
        time_column: None,
        partition_by: Vec::new(),
        sort_keys: Vec::new(),
        bloom_columns: vec!["label".to_owned()],
    };

    // An identical explicit definition from another Run reuses the table.
    let first = trial(&experiments, "scoring", "first").await;
    let output = first
        .log_table(
            "predictions",
            &predictions(&[("a", 0.1)]),
            Some(layout.clone()),
        )
        .await
        .expect("the output registers");
    let second = trial(&experiments, "scoring", "second").await;
    let reused = second
        .log_table(
            "predictions",
            &predictions(&[("b", 0.2)]),
            Some(layout.clone()),
        )
        .await
        .expect("an identical definition reuses the table");
    assert_eq!(reused, output);

    // Two Runs registering one new output at once share its table.
    let (mine, theirs) = (predictions(&[("c", 0.3)]), predictions(&[("d", 0.4)]));
    let (left, right) = tokio::join!(
        first.log_table("calibration", &mine, None),
        second.log_table("calibration", &theirs, None),
    );
    let calibration = left.expect("the first registration answers");
    assert_eq!(right.expect("the second registration answers"), calibration);

    // Unstorable, colliding and conflicting definitions are refused.
    let third = trial(&experiments, "scoring", "third").await;
    let label = || -> ArrayRef { Arc::new(StringArray::from(vec!["e"])) };
    let refused = [
        (
            "fresh",
            columns(vec![
                ("label", label()),
                ("count", Arc::new(UInt64Array::from(vec![1_u64]))),
            ]),
            None,
            "WYRD_VALA_400_BIFROST_UNSUPPORTED_TYPE",
        ),
        (
            "fresh",
            columns(vec![
                ("label", label()),
                ("note", Arc::new(NullArray::new(1))),
            ]),
            None,
            "WYRD_VALA_400_BIFROST_UNSUPPORTED_TYPE",
        ),
        (
            "fresh",
            columns(vec![("label", label()), ("run_id", label())]),
            None,
            "WYRD_VALA_400_BIFROST_RESERVED_COLUMN",
        ),
        (
            "fresh",
            columns(vec![("label", label()), ("experiment_name", label())]),
            None,
            "WYRD_EXPERIMENT_422_INVALID_INPUT",
        ),
        (
            "predictions",
            columns(vec![("label", label()), ("score", label())]),
            Some(layout.clone()),
            "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH",
        ),
        (
            "predictions",
            predictions(&[("e", 0.5)]),
            None,
            "WYRD_VALA_409_BIFROST_LAYOUT_MISMATCH",
        ),
    ];
    for (name, data, layout, code) in refused {
        let error = third
            .log_table(name, &data, layout)
            .await
            .expect_err("an incompatible output is refused");
        assert_eq!(error.code(), code, "{name}: {error}");
    }

    // A bound output checks a layout its caller states again.
    let error = first
        .log_table(
            "predictions",
            &predictions(&[("g", 0.7)]),
            Some(PhysicalLayoutWire {
                bloom_columns: Vec::new(),
                ..layout.clone()
            }),
        )
        .await
        .expect_err("another layout for a bound output is refused");
    assert_eq!(
        error.code(),
        "WYRD_VALA_409_BIFROST_LAYOUT_MISMATCH",
        "{error}"
    );

    // A refused batch on a bound output inserts nothing and keeps recording.
    first
        .log_table(
            "predictions",
            &columns(vec![("label", label()), ("score", label())]),
            None,
        )
        .await
        .expect_err("a batch outside the bound schema is refused");
    first
        .log_table("predictions", &predictions(&[("f", 0.6)]), None)
        .await
        .expect("the Run still appends");
    let first_id = first.run_id().clone();
    first
        .end(RunStatus::Finished)
        .await
        .expect("the Run still finishes");
    second.end(RunStatus::Finished).await.expect("the Run ends");
    third.end(RunStatus::Finished).await.expect("the Run ends");

    let mut datasets: Vec<String> = bifrost
        .list_tables()
        .await
        .expect("the tables list")
        .into_iter()
        .filter(|entry| entry.namespace == "bifrost.datasets")
        .map(|entry| format!("{}.{}", entry.namespace, entry.name))
        .collect();
    datasets.sort();
    let mut expected = vec![output.table_name.clone(), calibration.table_name.clone()];
    expected.sort();
    assert_eq!(datasets, expected, "no forked or partial destination");
    let labels: Vec<Labelled> = bifrost
        .sql_as(
            &format!("SELECT label FROM {} ORDER BY label", output.table_name),
            &[],
        )
        .await
        .expect("the rows read");
    assert_eq!(
        labels
            .iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>(),
        ["a", "b", "f"]
    );
    let _record = read_until(&experiments, &first_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;
    let artifacts = artifacts_until(&experiments, &first_id, |items| items.len() == 2).await;
    let mut names: Vec<String> = artifacts
        .into_iter()
        .filter_map(|artifact| match artifact {
            RunArtifact::Table { path, .. } => Some(path),
            RunArtifact::File { .. } => None,
        })
        .collect();
    names.sort();
    assert_eq!(names, ["calibration", "predictions"]);
    deployment.shutdown().await;
}

/// One output row's label.
#[derive(Debug, serde::Deserialize)]
struct Labelled {
    label: String,
}

/// A Run that bound an output with its own layout, stopped unfinished and
/// was resumed appends to that output without restating the layout: the same
/// table keeps its layout, both appends land once, and the Run closes with
/// the exact total and a complete recording. A layout that conflicts with the
/// bound one is still refused after resume.
///
/// # Panics
/// Panics when the resumed append is refused, forks or loses the layout, a
/// row is lost or duplicated, or the conflicting layout is accepted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_resumed_run_appends_to_its_custom_layout_output() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let bifrost = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let layout = PhysicalLayoutWire {
        time_column: None,
        partition_by: Vec::new(),
        sort_keys: Vec::new(),
        bloom_columns: vec!["label".to_owned()],
    };

    let first = trial(&experiments, "resumed-scoring", "interrupted").await;
    let run_id = first.run_id().clone();
    let output = first
        .log_table(
            "predictions",
            &predictions(&[("a", 0.1)]),
            Some(layout.clone()),
        )
        .await
        .expect("the output registers with its layout");
    drop(first);

    let resumed = experiments
        .resume_run(&run_id, ResumeRun::default())
        .await
        .expect("the unfinished Run resumes");
    let appended = resumed
        .log_table("predictions", &predictions(&[("b", 0.2)]), None)
        .await
        .expect("the resumed Run appends to its bound output");
    assert_eq!(appended, output, "the same destination");
    let error = resumed
        .log_table(
            "predictions",
            &predictions(&[("c", 0.3)]),
            Some(PhysicalLayoutWire {
                bloom_columns: Vec::new(),
                ..layout.clone()
            }),
        )
        .await
        .expect_err("a conflicting layout is still refused");
    assert_eq!(
        error.code(),
        "WYRD_VALA_409_BIFROST_LAYOUT_MISMATCH",
        "{error}"
    );
    resumed
        .end(RunStatus::Finished)
        .await
        .expect("the Run ends");

    let _record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;
    let artifacts = artifacts_until(&experiments, &run_id, |items| !items.is_empty()).await;
    assert_eq!(
        artifacts
            .iter()
            .filter_map(|artifact| match artifact {
                RunArtifact::Table {
                    path,
                    table_uid,
                    table_name,
                    ..
                } => Some((path.as_str(), table_uid.as_str(), table_name.as_str())),
                RunArtifact::File { .. } => None,
            })
            .collect::<Vec<_>>(),
        [(
            output.name.as_str(),
            output.table_uid.as_str(),
            output.table_name.as_str()
        )]
    );
    let rows = output_rows(&bifrost, &output.table_name, &run_id).await;
    assert_eq!(
        rows.iter()
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    let (namespace, name) = output
        .table_name
        .rsplit_once('.')
        .expect("a qualified table name");
    let described = bifrost
        .describe_table(namespace, name)
        .await
        .expect("the destination describes");
    assert_eq!(described.entry.table_uid, output.table_uid);
    let blooms = &described.physical_layout.bloom_columns;
    for column in [
        "experiment_card_uid",
        "experiment_name",
        "experiment_version",
        "run_id",
        "label",
    ] {
        assert!(blooms.iter().any(|bloom| bloom == column), "{blooms:?}");
    }
    deployment.shutdown().await;
}

/// A rendered 2×1 PNG image.
const PNG: &[u8] = include_bytes!("fixtures/green.png");

/// A rendered 1×1 JPEG image.
const JPEG: &[u8] = include_bytes!("fixtures/red.jpg");

/// The plot redrawn: another rendered PNG image.
const REDRAWN: &[u8] = include_bytes!("fixtures/blue.png");

/// A listing of every Artifact Card.
fn artifacts() -> ListCardsRequest {
    ListCardsRequest {
        kind: Some(CardKind::Artifact),
        name: None,
        version_range: None,
        status: None,
        filter: None,
        include_prerelease: false,
        order: None,
        limit: Some(200),
        cursor: None,
    }
}

/// The published versions of the Artifact named like `card`, oldest first.
///
/// # Panics
/// Panics when the registry cannot be listed.
async fn versions(cards: &Cards, card: &CardRef) -> Vec<String> {
    let mut versions: Vec<String> = cards
        .list(artifacts())
        .await
        .expect("the registry lists")
        .items
        .into_iter()
        .filter(|listed| listed.name == card.name)
        .map(|listed| listed.version.to_string())
        .collect();
    versions.sort();
    versions
}

/// The Run's Artifact inventory, with or without history.
///
/// # Panics
/// Panics when the inventory cannot be read.
async fn inventory(
    experiments: &Experiments,
    run_id: &RunId,
    history: bool,
) -> Vec<(String, String, bool)> {
    let query = RunArtifactsQuery {
        history,
        limit: Some(200),
        ..RunArtifactsQuery::default()
    };
    experiments
        .list_artifacts(run_id, &query)
        .await
        .expect("the inventory reads")
        .items
        .into_iter()
        .filter_map(|artifact| match artifact {
            RunArtifact::File {
                path,
                storage_path,
                current,
                ..
            } => Some((path, storage_path, current)),
            RunArtifact::Table { .. } => None,
        })
        .collect()
}

/// A scientist publishes what a trial produced and links the Cards it used:
/// each helper returns the exact Card, an existing Artifact is attached
/// without another upload, changed content at one path keeps its history,
/// and an unsafe path or a mislabeled image publishes nothing.
///
/// # Panics
/// Panics when an output does not publish, link or read back as recorded.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_trial_publishes_outputs_and_links_cards() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let cards = deployment.cards().await;
    let training = data(&cards, "churn-training-data").await;
    let classifier = model(&cards, "churn-classifier").await;
    let run = trial(&experiments, "churn_prediction", "published").await;
    let run_id = run.run_id().clone();

    let linked = run
        .log_data(training.clone())
        .await
        .expect("the Data links");
    assert_eq!(linked, training);
    run.log_metric(sample("auc", 0.91, 1))
        .expect("a metric queues right after the link");
    let wrong = run
        .log_data(classifier.clone())
        .await
        .expect_err("log_data links only a Data Card");
    assert_eq!(wrong.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
    let output = run
        .log_card(classifier.clone())
        .await
        .expect("the Model links");
    assert_eq!(output, classifier);

    let plot = run
        .log_plot(PNG, "plots/roc.png")
        .await
        .expect("the plot publishes");
    assert_eq!(plot.kind, CardKind::Artifact);
    let text = run
        .log_text("auc rose after step 3", "notes/summary.txt")
        .await
        .expect("the text publishes");
    let json = run
        .log_json(&serde_json::json!({"auc": 0.91}), "metrics/final.json")
        .await
        .expect("the JSON publishes");
    let dir = tempfile::tempdir().expect("a directory is created");
    let report = dir.path().join("report.csv");
    std::fs::write(&report, "step,auc\n1,0.91\n").expect("the report is written");
    let reports = dir.path().join("reports");
    std::fs::create_dir_all(reports.join("by-step")).expect("the tree is created");
    std::fs::write(reports.join("a.txt"), "a").expect("a file is written");
    std::fs::write(reports.join("by-step/b.txt"), "b").expect("a file is written");
    let file = run
        .log_artifact(report.as_path(), None)
        .await
        .expect("the file publishes");
    let tree = run
        .log_artifact(reports.as_path(), Some("outputs/reports"))
        .await
        .expect("the directory publishes");
    let attached = run
        .log_artifact(file.clone(), Some("attached/report.csv"))
        .await
        .expect("the existing Artifact attaches");
    assert_eq!(attached, file);
    assert_eq!(
        versions(&cards, &file).await,
        vec![file.version.to_string()]
    );
    let files = cards
        .list_artifacts(CardSelector::exact(tree.clone()))
        .await
        .expect("the collection lists");
    let mut paths: Vec<String> = files
        .artifacts
        .into_iter()
        .map(|file| file.relative_path.to_string())
        .collect();
    paths.sort();
    assert_eq!(paths, vec!["a.txt".to_owned(), "by-step/b.txt".to_owned()]);

    // Changed content at one path is a new snapshot; the same content again
    // is the snapshot already published.
    let changed = run
        .log_plot(JPEG, "plots/roc.jpg")
        .await
        .expect("a JPEG publishes");
    assert_eq!(changed.kind, CardKind::Artifact);
    let replotted = run
        .log_plot(REDRAWN, "plots/roc.png")
        .await
        .expect("the new snapshot publishes");
    assert_eq!(replotted.name, plot.name);
    assert_ne!(replotted.version, plot.version);
    let again = run
        .log_plot(REDRAWN, "plots/roc.png")
        .await
        .expect("the same snapshot attaches");
    assert_eq!(again, replotted);
    // A rendered image file publishes its bytes: the same image as a file is
    // the snapshot its bytes published, and a JPEG file publishes as one.
    let redrawn_file = dir.path().join("redrawn.png");
    std::fs::write(&redrawn_file, REDRAWN).expect("the image file is written");
    let from_file = run
        .log_plot_file(&redrawn_file, "plots/roc.png")
        .await
        .expect("the image file publishes");
    assert_eq!(from_file, replotted);
    let jpeg_file = dir.path().join("pr.jpeg");
    std::fs::write(&jpeg_file, JPEG).expect("the image file is written");
    let pr_curve = run
        .log_plot_file(&jpeg_file, "plots/pr.jpeg")
        .await
        .expect("a JPEG file publishes");
    assert_eq!(pr_curve.kind, CardKind::Artifact);

    // Refused outputs publish nothing.
    let before = cards
        .list(artifacts())
        .await
        .expect("the registry lists")
        .items
        .len();
    for (image, path) in [
        (PNG, "../escape.png"),
        (PNG, "plots//roc.png"),
        (PNG, "/plots/roc.png"),
        (JPEG, "plots/mislabeled.png"),
        (&b"not an image"[..], "plots/text.png"),
        (PNG, "plots/roc.gif"),
    ] {
        let refused = run
            .log_plot(image, path)
            .await
            .expect_err("an unsafe path or invalid image is refused");
        assert_eq!(
            refused.code(),
            "WYRD_EXPERIMENT_422_INVALID_INPUT",
            "{path}"
        );
    }
    let text_file = dir.path().join("text.png");
    std::fs::write(&text_file, "not an image").expect("the file is written");
    for (file, path) in [
        (jpeg_file.clone(), "plots/mislabeled.png"),
        (text_file, "plots/text.png"),
        (dir.path().join("missing.png"), "plots/missing.png"),
        (redrawn_file.clone(), "plots/roc.gif"),
    ] {
        let refused = run
            .log_plot_file(&file, path)
            .await
            .expect_err("a missing, mislabeled or invalid image file is refused");
        assert_eq!(
            refused.code(),
            "WYRD_EXPERIMENT_422_INVALID_INPUT",
            "{path}"
        );
    }
    let refused = run
        .log_json(&serde_json::json!([1]), "metrics/final.txt")
        .await
        .expect_err("JSON needs a .json path");
    assert_eq!(refused.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
    let refused = run
        .log_text("x", "a/../b.txt")
        .await
        .expect_err("traversal is refused");
    assert_eq!(refused.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");
    let after = cards
        .list(artifacts())
        .await
        .expect("the registry lists")
        .items
        .len();
    assert_eq!(after, before, "a refused output published nothing");

    run.end(RunStatus::Finished).await.expect("the Run ends");
    let record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished && record.cards.len() == 2
    })
    .await;
    let linked: Vec<CardRef> = record
        .cards
        .iter()
        .map(|association| association.card.clone())
        .collect();
    assert!(linked.contains(&training));
    assert!(linked.contains(&classifier));

    let current = inventory(&experiments, &run_id, false).await;
    let uid_of = |card: &CardRef| card.uid.as_ref().expect("uid").to_string();
    for (expected_path, expected_card) in [
        ("plots/roc.png", &replotted),
        ("plots/roc.jpg", &changed),
        ("plots/pr.jpeg", &pr_curve),
        ("notes/summary.txt", &text),
        ("metrics/final.json", &json),
        ("report.csv", &file),
        ("outputs/reports/a.txt", &tree),
        ("outputs/reports/by-step/b.txt", &tree),
        ("attached/report.csv", &file),
    ] {
        let uid = uid_of(expected_card);
        assert!(
            current.iter().any(|(path, storage_path, is_current)| {
                path == expected_path && storage_path.contains(&uid) && *is_current
            }),
            "{expected_path} ({uid}) is current: {current:?}"
        );
    }
    let history = inventory(&experiments, &run_id, true).await;
    let plot_uid = uid_of(&plot);
    let replotted_uid = uid_of(&replotted);
    assert!(
        history.iter().any(|(path, storage_path, is_current)| {
            path == "plots/roc.png" && storage_path.contains(&plot_uid) && !*is_current
        }),
        "earlier plot snapshot in history: {history:?}"
    );
    assert!(
        history.iter().any(|(path, storage_path, is_current)| {
            path == "plots/roc.png" && storage_path.contains(&replotted_uid) && *is_current
        }),
        "current plot snapshot in history: {history:?}"
    );

    // One call of several batches appends them in order to one output, and
    // the same rows split at other batch boundaries read back the same.
    let bifrost = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let schema = predictions(&[]).schema();
    let chunked = trial(&experiments, "churn_prediction", "chunked").await;
    let chunked_id = chunked.run_id().clone();
    let rows = [("a", 0.1), ("b", 0.2), ("c", 0.3)];
    let whole = chunked
        .log_table_batches(
            "chunks",
            Arc::clone(&schema),
            [Ok(predictions(&rows))],
            None,
        )
        .await
        .expect("one batch appends");
    let split = chunked
        .log_table_batches(
            "chunks",
            Arc::clone(&schema),
            [
                Ok(predictions(&rows[..1])),
                Ok(predictions(&[])),
                Ok(predictions(&rows[1..])),
            ],
            None,
        )
        .await
        .expect("several batches append as one call");
    assert_eq!(split, whole);
    chunked
        .end(RunStatus::Finished)
        .await
        .expect("the Run ends");
    let _record = read_until(&experiments, &chunked_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;
    let chunked_artifacts =
        artifacts_until(&experiments, &chunked_id, |items| !items.is_empty()).await;
    assert!(chunked_artifacts.iter().any(|artifact| matches!(
        artifact,
        RunArtifact::Table { path, table_uid, .. }
            if path == "chunks" && table_uid == &whole.table_uid
    )));
    let labels: Vec<String> = output_rows(&bifrost, &whole.table_name, &chunked_id)
        .await
        .into_iter()
        .map(|row| row.label)
        .collect();
    assert_eq!(labels, ["a", "a", "b", "b", "c", "c"]);

    // A row over the frame ceiling is refused. Rows accepted before it in the
    // same call stay, exactly once, and the Run can no longer finish; a
    // refusal before anything was accepted leaves the Run recording.
    let oversized = "x".repeat(5 * 1024 * 1024);
    for (batches, accepted) in [
        (
            vec![
                predictions(&[("accepted", 0.1)]),
                predictions(&[(&oversized, 0.2)]),
            ],
            vec!["accepted"],
        ),
        (
            vec![predictions(&[
                ("first", 0.1),
                ("second", 0.2),
                (&oversized, 0.3),
            ])],
            vec!["first", "second"],
        ),
        (
            vec![
                predictions(&[(&oversized, 0.1)]),
                predictions(&[("never sent", 0.2)]),
            ],
            vec![],
        ),
    ] {
        let partial = trial(&experiments, "churn_prediction", "partial").await;
        let partial_id = partial.run_id().clone();
        let output = partial
            .log_table("notes", &predictions(&[]), None)
            .await
            .expect("an empty table binds the output");
        let refused = partial
            .log_table_batches(
                "notes",
                Arc::clone(&schema),
                batches.into_iter().map(Ok),
                None,
            )
            .await
            .expect_err("the oversized row is refused");
        assert_eq!(refused.code(), "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE");
        let landed: Vec<String> = output_rows(&bifrost, &output.table_name, &partial_id)
            .await
            .into_iter()
            .map(|row| row.label)
            .collect();
        assert_eq!(landed, accepted);
        if accepted.is_empty() {
            partial
                .log_table("notes", &predictions(&[("recovered", 0.4)]), None)
                .await
                .expect("the Run keeps recording");
            partial
                .end(RunStatus::Finished)
                .await
                .expect("the Run ends");
        } else {
            let failed = partial
                .end(RunStatus::Finished)
                .await
                .expect_err("a partial table call cannot finish");
            assert_eq!(failed.code(), "WYRD_CLIENT_413_PAYLOAD_TOO_LARGE");
            let record = experiments
                .get_run(&partial_id)
                .await
                .expect("the Run reads");
            assert_eq!(record.summary.status, RunStatus::Running);
        }
    }

    // Dropping a call while it waits for its next batch, after an earlier
    // batch was accepted, keeps that batch exactly once, and the Run can no
    // longer finish.
    let dropped = trial(&experiments, "churn_prediction", "dropped").await;
    let dropped_id = dropped.run_id().clone();
    let output = dropped
        .log_table("notes", &predictions(&[]), None)
        .await
        .expect("an empty table binds the output");
    let (pulled, waiting) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let mut pulled = Some(pulled);
    let mut first = Some(predictions(&[("accepted", 0.1)]));
    let batches = std::iter::from_fn(move || {
        if let Some(batch) = first.take() {
            return Some(Ok(batch));
        }
        if let Some(pulled) = pulled.take() {
            let _ = pulled.send(());
            let _ = held.recv();
        }
        None
    });
    tokio::select! {
        result = dropped.log_table_batches("notes", Arc::clone(&schema), batches, None) => {
            panic!("the call waits for its second batch: {result:?}");
        }
        second = waiting => second.expect("the second batch is requested"),
    }
    drop(release);
    let landed: Vec<String> = output_rows(&bifrost, &output.table_name, &dropped_id)
        .await
        .into_iter()
        .map(|row| row.label)
        .collect();
    assert_eq!(landed, ["accepted"]);
    let failed = dropped
        .end(RunStatus::Finished)
        .await
        .expect_err("a dropped partial call cannot finish");
    assert_eq!(failed.code(), "WYRD_SPEC_500_INTERNAL");
    let record = experiments
        .get_run(&dropped_id)
        .await
        .expect("the Run reads");
    assert_eq!(record.summary.status, RunStatus::Running);
}

/// A published output whose Run association is refused keeps its exact
/// reference: the Run stays open, and a resumed handle attaches the same
/// Artifact without publishing it again.
///
/// # Panics
/// Panics when the published reference is lost or published twice.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_published_output_survives_a_refused_association() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let cards = deployment.cards().await;
    let run = trial(&experiments, "churn_prediction", "refused-link").await;
    let run_id = run.run_id().clone();

    // An exact reference the registry does not hold passes local validation;
    // the server refuses the batch that carries it.
    let missing = CardRef {
        name: "never-declared".parse().expect("a valid name"),
        uid: None,
        ..data(&cards, "declared-data").await
    };
    run.log_card(missing).await.expect("the card link queues");
    let summary = run
        .log_text("written before the refusal", "notes/summary.txt")
        .await
        .expect("publication returns its exact reference");
    let failed = run
        .end(RunStatus::Finished)
        .await
        .expect_err("the refused batch fails the end");
    assert_eq!(failed.code(), "WYRD_REGISTRY_404_CARD_NOT_FOUND");

    let resumed = experiments
        .resume_run(&run_id, ResumeRun::default())
        .await
        .expect("the Run is still open");
    let attached = resumed
        .log_artifact(summary.clone(), Some("notes/summary.txt"))
        .await
        .expect("the published Artifact attaches");
    assert_eq!(attached, summary);
    resumed
        .end(RunStatus::Finished)
        .await
        .expect("the Run ends");
    assert_eq!(
        versions(&cards, &summary).await,
        vec![summary.version.to_string()]
    );
    let _record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;
    let outputs = artifacts_until(&experiments, &run_id, |items| !items.is_empty()).await;
    let summary_uid = summary.uid.as_ref().expect("uid").to_string();
    assert!(
        outputs.iter().any(|artifact| matches!(
            artifact,
            RunArtifact::File { path, storage_path, current: true, .. }
                if path == "notes/summary.txt" && storage_path.contains(&summary_uid)
        )),
        "expected summary artifact in {outputs:?}"
    );
}

/// One hardware sample row the producing client recorded, as the shared
/// Bifrost query API reads it back.
#[derive(Debug, serde::Deserialize)]
struct HardwareRow {
    /// The `name` column.
    name: String,
    /// The `value` column.
    value: f64,
}

/// A trial that records hardware samples its own host and process while it
/// trains: host CPU per core, host memory, interval network bytes, and the
/// process's resident memory and interval disk bytes all read back with
/// their producer, unit, scope, resource and interval, apart from the
/// trial's own metrics. A trial without hardware recording samples nothing,
/// and resuming without it keeps what was recorded.
///
/// # Panics
/// Panics when a sample is missing, mislabeled or invented.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_trial_samples_its_hardware() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let start = StartRun::builder("churn_prediction")
        .run_name("sampled")
        .record_hardware(true)
        .build()
        .expect("the start is valid");
    let run = experiments.start_run(start).await.expect("the Run starts");
    let run_id = run.run_id().clone();
    for step in 1..=3 {
        // One training step's worth of time, so CPU usage has an interval.
        tokio::time::sleep(Duration::from_millis(400)).await;
        run.log_metric(sample("loss", 1.0 / f64::from(step), i64::from(step)))
            .expect("the metric queues");
    }
    let sampled = read_until(&experiments, &run_id, |record| {
        !record.hardware.measurements.is_empty()
    })
    .await;
    assert!(sampled.hardware.enabled);
    // The handle is gone without ending: a resumed handle that does not
    // sample keeps the Run's hardware as recorded.
    drop(run);
    let resumed = experiments
        .resume_run(&run_id, ResumeRun::default())
        .await
        .expect("the Run resumes");
    resumed
        .log_metric(sample("loss", 0.2, 4))
        .expect("the metric queues");
    resumed
        .end(RunStatus::Finished)
        .await
        .expect("the Run ends");
    let record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished && !record.hardware.measurements.is_empty()
    })
    .await;
    assert!(record.hardware.enabled, "{:?}", record.hardware);
    for prefix in [
        "cpu.cpu_percent_utilization",
        "cpu.cpu_percent_per_core.",
        "memory.total_memory",
        "memory.used_percent_memory",
        "network.bytes_recv",
        "network.bytes_sent",
        "process.resident_memory",
        "process.disk_read_bytes",
        "process.disk_written_bytes",
    ] {
        assert!(
            record
                .hardware
                .measurements
                .iter()
                .any(|recorded| recorded.starts_with(prefix)),
            "{prefix} in {:?}",
            record.hardware
        );
    }

    let bifrost = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let rows: Vec<HardwareRow> = bifrost
        .sql_as(
            "SELECT name, value \
               FROM bifrost.experiments.hardware WHERE run_id = $1 \
              ORDER BY observed_at, record_ordinal",
            &[QueryParam::String(run_id.to_string())],
        )
        .await
        .expect("the hardware samples read");
    assert!(!rows.is_empty(), "hardware samples were recorded");
    let exact = |name: &str| -> f64 {
        rows.iter()
            .find(|row| row.name == name)
            .unwrap_or_else(|| panic!("{name} is sampled"))
            .value
    };
    assert!((0.0..=100.0).contains(&exact("cpu.cpu_percent_utilization")));
    assert!(exact("memory.total_memory") > 0.0);
    exact("memory.used_memory");
    exact("memory.free_memory");
    exact("memory.available_memory");
    assert!((0.0..=100.0).contains(&exact("memory.used_percent_memory")));
    assert!(exact("network.bytes_recv") >= 0.0);
    assert!(exact("network.bytes_sent") >= 0.0);
    assert!(
        rows.iter()
            .any(|row| row.name.starts_with("cpu.cpu_percent_per_core.")),
        "per-core CPU measurements are qualified by core name"
    );
    assert!(exact("process.resident_memory") > 0.0);
    assert!(exact("process.disk_read_bytes") >= 0.0);
    assert!(exact("process.disk_written_bytes") >= 0.0);
    let metrics: Vec<RecordedMetricName> = bifrost
        .sql_as(
            "SELECT DISTINCT name FROM bifrost.experiments.metrics WHERE run_id = $1",
            &[QueryParam::String(run_id.to_string())],
        )
        .await
        .expect("the metrics read");
    assert_eq!(
        metrics,
        [RecordedMetricName {
            name: "loss".to_owned()
        }]
    );

    let plain = trial(&experiments, "churn_prediction", "unsampled").await;
    let plain_id = plain.run_id().clone();
    plain.end(RunStatus::Finished).await.expect("the Run ends");
    let plain = read_until(&experiments, &plain_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;
    assert!(!plain.hardware.enabled);
    assert!(plain.hardware.measurements.is_empty());
    assert!(plain.hardware.limitations.is_empty());
    deployment.shutdown().await;
}

/// Ending right after a burst that fills the Run's local queue keeps every
/// accepted metric, and the final hardware sample the full queue refused is
/// recorded as a limitation of this producer rather than silently lost.
///
/// # Panics
/// Panics when an accepted metric is missing or the final sample leaves no
/// trace.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_full_queue_at_end_records_the_final_sample_as_a_limitation() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let start = StartRun::builder("churn_prediction")
        .run_name("saturated")
        .record_hardware(true)
        .build()
        .expect("the start is valid");
    let run = experiments.start_run(start).await.expect("the Run starts");
    let run_id = run.run_id().clone();
    // The queue holds 10,000 records, the sampler's own state among them;
    // this burst fills it well within delivery's one-second interval.
    let burst: Vec<Metric> = (0..9_000).map(|step| sample("loss", 1.0, step)).collect();
    run.log_metrics(&burst).expect("the burst queues");
    let mut accepted = 9_000;
    let refused = loop {
        match run.log_metric(sample("loss", 1.0, accepted)) {
            Ok(()) => accepted += 1,
            Err(refused) => break refused,
        }
    };
    assert_eq!(refused.code(), "WYRD_CLIENT_429_QUEUE_FULL");

    run.end(RunStatus::Finished).await.expect("the Run ends");

    let record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished && !record.hardware.limitations.is_empty()
    })
    .await;
    assert!(record.hardware.enabled, "{:?}", record.hardware);
    let limited: Vec<&str> = record
        .hardware
        .limitations
        .iter()
        .filter(|limitation| limitation.reason.contains("queue was full"))
        .map(|limitation| limitation.measurement.as_str())
        .collect();
    assert!(
        limited.contains(&"memory.total_memory") && limited.contains(&"process.resident_memory"),
        "the refused final sample is a recorded limitation: {:?}",
        record.hardware
    );
    let bifrost = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let [count]: [MetricCount; 1] = bifrost
        .sql_as(
            "SELECT COUNT(*) AS rows FROM bifrost.experiments.metrics WHERE run_id = $1",
            &[QueryParam::String(run_id.to_string())],
        )
        .await
        .expect("the metrics read")
        .try_into()
        .expect("one count");
    assert_eq!(count.rows, accepted, "every accepted metric is recorded");
    deployment.shutdown().await;
}

/// The number of recorded metric rows of a Run.
#[derive(Debug, serde::Deserialize)]
struct MetricCount {
    /// The `rows` column.
    rows: i64,
}

/// One distinct user metric name of a Run.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct RecordedMetricName {
    /// The `name` column.
    name: String,
}

/// One row of portable `TableData` as Bifrost reads it back.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct PortableRow {
    label: Option<String>,
    actual: Option<i64>,
    probability: Option<f64>,
    kept: Option<bool>,
}

/// Portable rows of `cells` under `columns`.
///
/// # Panics
/// Panics when the rows are malformed.
fn portable(columns: &[&str], rows: Vec<Vec<serde_json::Value>>) -> TableData {
    TableData::new(
        columns.iter().map(|&column| column.to_owned()).collect(),
        rows,
    )
    .expect("the rows are well formed")
}

/// Portable scalar/null rows infer ordered typed columns and append to a
/// native output; an explicit schema types empty and all-null rows.
///
/// # Panics
/// Panics when the rows are not registered, typed or read back as given.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn portable_rows_record_a_typed_table() {
    use serde_json::{Value, json};

    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let bifrost = Bifrost::connect_with(&deployment.admin(), BifrostOptions::default())
        .await
        .expect("Bifrost connects");
    let run = trial(&experiments, "portable", "rows").await;
    let run_id = run.run_id().clone();

    let rows = portable(
        &["label", "actual", "probability", "kept"],
        vec![
            vec![json!("a"), json!(1), json!(0.5), json!(true)],
            vec![Value::Null, json!(i64::MIN), json!(1), Value::Null],
            vec![json!("c"), Value::Null, Value::Null, json!(false)],
        ],
    );
    let batch = rows.to_batch(None).expect("the column types infer");
    let inferred: Vec<(String, DataType)> = batch
        .schema()
        .fields()
        .iter()
        .map(|field| (field.name().clone(), field.data_type().clone()))
        .collect();
    assert_eq!(
        inferred,
        [
            ("label".to_owned(), DataType::Utf8),
            ("actual".to_owned(), DataType::Int64),
            ("probability".to_owned(), DataType::Float64),
            ("kept".to_owned(), DataType::Boolean),
        ]
    );
    let scores = run
        .log_table("scores", &batch, None)
        .await
        .expect("the rows append");
    let typed = Arc::new(Schema::new(vec![
        Field::new("note", DataType::Utf8, true),
        Field::new("weight", DataType::Float64, true),
    ]));
    let held = portable(&["note", "weight"], vec![vec![Value::Null, Value::Null]])
        .to_batch(Some(Arc::clone(&typed)))
        .expect("a schema types an all-null row");
    let held = run
        .log_table("held", &held, None)
        .await
        .expect("the typed rows append");
    let empty = portable(&["note", "weight"], Vec::new())
        .to_batch(Some(typed))
        .expect("a schema types empty rows");
    let empty = run
        .log_table("empty", &empty, None)
        .await
        .expect("a typed empty output registers");
    for (case, untyped) in [
        (
            "untyped all-null",
            portable(&["a"], vec![vec![Value::Null]]),
        ),
        ("untyped empty", portable(&["a"], Vec::new())),
        (
            "mixed kinds",
            portable(&["a"], vec![vec![json!("x")], vec![json!(1)]]),
        ),
    ] {
        let error = untyped.to_batch(None).expect_err(case);
        assert_eq!(error.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT", "{case}");
    }
    run.end(RunStatus::Finished).await.expect("the Run ends");

    let _record = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;
    let artifacts = artifacts_until(&experiments, &run_id, |items| items.len() == 3).await;
    let mut table_names: Vec<String> = artifacts
        .into_iter()
        .filter_map(|artifact| match artifact {
            RunArtifact::Table { path, .. } => Some(path),
            RunArtifact::File { .. } => None,
        })
        .collect();
    table_names.sort();
    assert_eq!(table_names, ["empty", "held", "scores"]);
    assert_ne!(held.table_name, empty.table_name);
    let read: Vec<PortableRow> = bifrost
        .sql_as(
            &format!(
                "SELECT label, actual, probability, kept FROM {} WHERE run_id = $1 \
                  ORDER BY label NULLS FIRST",
                scores.table_name
            ),
            &[QueryParam::String(run_id.to_string())],
        )
        .await
        .expect("the rows read");
    assert_eq!(
        read,
        [
            PortableRow {
                label: None,
                actual: Some(i64::MIN),
                probability: Some(1.0),
                kept: None
            },
            PortableRow {
                label: Some("a".to_owned()),
                actual: Some(1),
                probability: Some(0.5),
                kept: Some(true)
            },
            PortableRow {
                label: Some("c".to_owned()),
                actual: None,
                probability: None,
                kept: Some(false)
            },
        ]
    );
    deployment.shutdown().await;
}

/// A recorded output downloads as verified bytes: the path's current
/// snapshot, an explicitly selected earlier one, and a directory with its
/// relative paths, without recording anything on the Run. A path the Run has
/// no output at, an Artifact it never recorded there, an unknown Run, another
/// tenant and a caller without read permission are refused.
///
/// # Panics
/// Panics when downloaded bytes differ from the published ones or a refused
/// selection downloads.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn a_recorded_artifact_downloads_current_and_earlier_bytes() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);
    let run = trial(&experiments, "downloads", "snapshots").await;
    let run_id = run.run_id().clone();
    let first = run
        .log_text("first", "notes/summary.txt")
        .await
        .expect("the first snapshot publishes");
    let second = run
        .log_text("second take", "notes/summary.txt")
        .await
        .expect("the replacement publishes");
    assert_ne!(first, second);
    let source = tempfile::tempdir().expect("a directory is created");
    std::fs::create_dir_all(source.path().join("by-step")).expect("the tree is created");
    std::fs::write(source.path().join("a.txt"), "a").expect("a file is written");
    std::fs::write(source.path().join("by-step/b.txt"), "bb").expect("a file is written");
    let tree = run
        .log_artifact(source.path(), Some("outputs"))
        .await
        .expect("the directory publishes");
    run.end(RunStatus::Finished).await.expect("the Run ends");
    let before = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;
    let _ = artifacts_until(&experiments, &run_id, |items| items.len() >= 3).await;

    let work = tempfile::tempdir().expect("a directory is created");
    let current = work.path().join("current");
    let outcome = experiments
        .download_artifact(&run_id, "notes/summary.txt", &current, None)
        .await
        .expect("the current snapshot downloads");
    assert_eq!(outcome.bytes_written, 11);
    assert_eq!(
        std::fs::read_to_string(current.join("summary.txt")).expect("the file reads"),
        "second take"
    );
    let earlier = work.path().join("earlier");
    let outcome = experiments
        .download_artifact(&run_id, "notes/summary.txt", &earlier, Some(&first))
        .await
        .expect("the selected snapshot downloads");
    assert_eq!(outcome.bytes_written, 5);
    assert_eq!(
        std::fs::read_to_string(earlier.join("summary.txt")).expect("the file reads"),
        "first"
    );
    // A later download into the same destination replaces it.
    experiments
        .download_artifact(&run_id, "notes/summary.txt", &earlier, Some(&second))
        .await
        .expect("the current snapshot downloads by reference");
    assert_eq!(
        std::fs::read_to_string(earlier.join("summary.txt")).expect("the file reads"),
        "second take"
    );
    let outputs = work.path().join("outputs");
    let outcome = experiments
        .download_artifact(&run_id, "outputs", &outputs, Some(&tree))
        .await
        .expect("the directory downloads");
    assert_eq!(outcome.bytes_written, 3);
    assert_eq!(
        std::fs::read_to_string(outputs.join("a.txt")).expect("reads"),
        "a"
    );
    assert_eq!(
        std::fs::read_to_string(outputs.join("by-step/b.txt")).expect("reads"),
        "bb"
    );

    let refused = work.path().join("refused");
    for (case, path, artifact) in [
        ("a path without an output", "notes/missing.txt", None),
        ("a prefix of a recorded path", "notes", None),
        (
            "an Artifact recorded at another path",
            "notes/summary.txt",
            Some(&tree),
        ),
    ] {
        let error = experiments
            .download_artifact(&run_id, path, &refused, artifact)
            .await
            .expect_err(case);
        assert_eq!(error.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT", "{case}");
    }
    let unknown = experiments
        .download_artifact(&RunId::new(), "notes/summary.txt", &refused, None)
        .await
        .expect_err("an unknown Run downloads nothing");
    assert_eq!(unknown.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");
    let foreign = Experiments::connect_with(
        &deployment.client(&deployment.other_tenant_admin("other-lab").await),
    )
    .await
    .expect("handle connects");
    let hidden = foreign
        .download_artifact(&run_id, "notes/summary.txt", &refused, None)
        .await
        .expect_err("another tenant's Run is absent");
    assert_eq!(hidden.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");
    let denied =
        Experiments::connect_with(&deployment.client(&deployment.key("no-tracking", &[]).await))
            .await
            .expect("handle connects");
    let forbidden = denied
        .download_artifact(&run_id, "notes/summary.txt", &refused, None)
        .await
        .expect_err("a caller without read permission is refused");
    assert!(forbidden.code().contains("_403_"), "{forbidden:?}");
    assert!(!refused.exists(), "a refused download writes nothing");

    let after = experiments.get_run(&run_id).await.expect("the Run reads");
    assert_eq!(after.cards, before.cards, "downloading records nothing");
    deployment.shutdown().await;
}

/// Forwarding responder that records every `(method, path_and_query)` sent
/// through a loopback proxy to the real `WyrdTestServer`.
struct RequestCaptureProxy {
    /// Upstream server base URL without trailing slash.
    upstream: String,
    /// Shared HTTP client for forwarding.
    client: reqwest::Client,
    /// Handle to the test's multi-threaded Tokio runtime.
    runtime: tokio::runtime::Handle,
    /// Captured `(method, path_and_query)` tuples in arrival order.
    requests: Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

impl wiremock::Respond for RequestCaptureProxy {
    fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
        let method = request.method.to_string();
        let path_and_query = request.url.query().map_or_else(
            || request.url.path().to_owned(),
            |query| format!("{}?{query}", request.url.path()),
        );
        self.requests
            .lock()
            .expect("request log")
            .push((method.clone(), path_and_query.clone()));
        let url = format!("{}{}", self.upstream, path_and_query);
        let req_method = reqwest::Method::from_bytes(method.as_bytes()).expect("valid method");
        let mut builder = self
            .client
            .request(req_method, url)
            .body(request.body.clone());
        for (name, value) in &request.headers {
            let name_str = name.as_str();
            if !name_str.eq_ignore_ascii_case("host")
                && !name_str.eq_ignore_ascii_case("content-length")
                && let Ok(val) = value.to_str()
            {
                builder = builder.header(name_str, val);
            }
        }
        let runtime = self.runtime.clone();
        let (status, headers, bytes) = std::thread::spawn(move || {
            runtime.block_on(async move {
                let answered = builder.send().await.expect("proxy forwards request");
                let status = answered.status().as_u16();
                let headers = answered.headers().clone();
                let bytes = answered.bytes().await.expect("proxy reads response");
                (status, headers, bytes)
            })
        })
        .join()
        .expect("proxy forwarding thread joins");
        let mut response = wiremock::ResponseTemplate::new(status).set_body_bytes(bytes.to_vec());
        for (name, value) in &headers {
            let name_str = name.as_str();
            if !name_str.eq_ignore_ascii_case("transfer-encoding")
                && !name_str.eq_ignore_ascii_case("connection")
                && !name_str.eq_ignore_ascii_case("content-length")
                && let Ok(val) = value.to_str()
            {
                response = response.insert_header(name_str, val);
            }
        }
        response
    }
}

/// Through the public Rust SDK with HTTP request capture:
/// - Repeating an unchanged typed parameter is a local no-op (no extra
///   `/records` or server lookup request).
/// - A changed parameter value fails locally with
///   `WYRD_EXPERIMENT_409_PARAMETER_CONFLICT` before enqueueing and is never
///   sent.
/// - A conflicting plural `log_parameters` call fails atomically without
///   partially updating the cache or queue.
/// - Repeating an unchanged file upload on the same Run and after sequential
///   resume reuses the remembered/restored reference without re-uploading;
///   changed content publishes a new snapshot.
/// - After sequential resume with visible readback, identical parameter
///   repeats succeed and changed values fail locally with no per-log server
///   lookup.
///
/// # Panics
/// Panics when a refused write is sent, an unchanged repeat triggers an
/// upload/record, or a resumed handle fails to restore its caches.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn sdk_parameter_cache_and_upload_dedup_avoid_redundant_requests() {
    let deployment = Deployment::start().await;
    let upstream = deployment
        .server()
        .base_url()
        .expect("bound HTTP URL")
        .trim_end_matches('/')
        .to_owned();
    let captured: Arc<std::sync::Mutex<Vec<(String, String)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let proxy = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::any())
        .respond_with(RequestCaptureProxy {
            upstream,
            client: reqwest::Client::new(),
            runtime: tokio::runtime::Handle::current(),
            requests: Arc::clone(&captured),
        })
        .mount(&proxy)
        .await;

    let key = deployment.key("sdk-cache-admin", &["admin"]).await;
    let proxied_client = wyrd_ai::WyrdClient::with_config(wyrd_ai::config::ClientConfig {
        grpc: wyrd_ai::transport::GrpcConfig {
            endpoint: deployment.server().grpc_url().expect("bound gRPC URL"),
            ..wyrd_ai::transport::GrpcConfig::default()
        },
        http: wyrd_ai::transport::HttpConfig {
            base_url: proxy.uri(),
            ..wyrd_ai::transport::HttpConfig::default()
        },
        credential: Some(key.into()),
        ..wyrd_ai::config::ClientConfig::default()
    })
    .expect("proxied client configures");
    let experiments = Experiments::connect_with(&proxied_client)
        .await
        .expect("experiments connects");
    let direct = tracking(&deployment);
    let cards = deployment.cards().await;

    let run = trial(&experiments, "cache_and_dedup", "trial-1").await;
    let run_id = run.run_id().clone();

    // 1. Record typed parameter and file, wait until both are visible.
    run.log_parameter(Parameter::new("lr", 0.01_f64).expect("valid"))
        .expect("first parameter queues");
    let v1 = run
        .log_text("v1 content", "notes/dedup.txt")
        .await
        .expect("first upload publishes");
    let _ = read_until(&direct, &run_id, |record| {
        record.summary.parameters.get("lr") == Some(&ParameterValue::Float(0.01))
    })
    .await;
    let _ = artifacts_until(&direct, &run_id, |items| !items.is_empty()).await;

    // 2. Clear request log; unchanged parameter repeat, changed parameter
    // conflict, plural atomicity conflict, and unchanged file repeat must
    // trigger ZERO HTTP requests.
    captured.lock().expect("request log").clear();
    run.log_parameter(Parameter::new("lr", 0.01_f64).expect("valid"))
        .expect("identical parameter repeat is a local no-op");
    let err = run
        .log_parameter(Parameter::new("lr", 0.02_f64).expect("valid"))
        .expect_err("changed parameter fails locally before enqueue");
    assert_eq!(err.code(), "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT");
    let plural_err = run
        .log_parameters(&[
            Parameter::new("batch_size", 32_i64).expect("valid"),
            Parameter::new("lr", 0.03_f64).expect("valid"),
        ])
        .expect_err("conflicting plural call fails atomically");
    assert_eq!(plural_err.code(), "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT");
    let v1_repeat = run
        .log_text("v1 content", "notes/dedup.txt")
        .await
        .expect("unchanged file reuses remembered reference");
    assert_eq!(v1_repeat, v1);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let sent_during_noops = captured.lock().expect("request log").clone();
    assert!(
        sent_during_noops.is_empty(),
        "no HTTP requests should be sent for unchanged repeats or local conflicts: {sent_during_noops:?}"
    );

    // Because the plural call was atomic, "batch_size" was never cached.
    run.log_parameter(Parameter::new("batch_size", 64_i64).expect("valid"))
        .expect("batch_size was not cached by the rejected plural call");
    let _ = read_until(&direct, &run_id, |record| {
        record.summary.parameters.get("batch_size") == Some(&ParameterValue::Int(64))
    })
    .await;
    drop(run);

    // 3. Sequential resume seeds both parameter and upload caches from visible
    // reads; afterwards, parameter checks and unchanged upload perform no
    // per-log lookup or re-upload.
    let resumed = experiments
        .resume_run(&run_id, ResumeRun::default())
        .await
        .expect("sequential resume succeeds");
    captured.lock().expect("request log").clear();
    resumed
        .log_parameter(Parameter::new("lr", 0.01_f64).expect("valid"))
        .expect("identical repeat succeeds after resume");
    let resumed_conflict = resumed
        .log_parameter(Parameter::new("lr", 0.99_f64).expect("valid"))
        .expect_err("changed parameter fails locally after resume");
    assert_eq!(
        resumed_conflict.code(),
        "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT"
    );
    let v1_resumed = resumed
        .log_text("v1 content", "notes/dedup.txt")
        .await
        .expect("unchanged upload after resume reuses restored reference");
    assert_eq!(v1_resumed, v1);
    assert_eq!(
        versions(&cards, &v1).await.len(),
        1,
        "unchanged upload published no extra version"
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let sent_after_resume = captured.lock().expect("request log").clone();
    assert!(
        sent_after_resume.is_empty(),
        "no per-log server lookup or re-upload after resume: {sent_after_resume:?}"
    );

    // 4. Changed content publishes a new snapshot.
    let v2 = resumed
        .log_text("v2 content", "notes/dedup.txt")
        .await
        .expect("changed content publishes a new snapshot");
    assert_ne!(v2, v1);
    resumed
        .end(RunStatus::Finished)
        .await
        .expect("healthy close drains and finishes");
    let _ = read_until(&direct, &run_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;
    let v2_uid = v2.uid.as_ref().expect("uid").to_string();
    let _ = artifacts_until(&direct, &run_id, |items| {
        items.iter().any(|artifact| {
            matches!(
                artifact,
                RunArtifact::File { path, storage_path, current: true, .. }
                    if path == "notes/dedup.txt" && storage_path.contains(&v2_uid)
            )
        })
    })
    .await;
    let work = tempfile::tempdir().expect("tempdir");
    direct
        .download_artifact(&run_id, "notes/dedup.txt", work.path(), None)
        .await
        .expect("current snapshot downloads");
    assert_eq!(
        std::fs::read_to_string(work.path().join("dedup.txt")).expect("reads"),
        "v2 content"
    );
    deployment.shutdown().await;
}

/// Attaching two prepublished snapshots at one path in reverse publication
/// order in a single batch makes the last attachment current, and history
/// pagination preserves both using `(run_sequence, record_ordinal)`.
///
/// # Panics
/// Panics when current selection, history pagination, or downloaded bytes
/// disagree with `(run_sequence, record_ordinal)` ordering.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn reverse_order_prepublished_snapshots_preserve_ordinal_history() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment);

    // Pre-publish two snapshots in order: older first, newer second.
    let prep = trial(&experiments, "ordinal_history", "prep").await;
    let prep_id = prep.run_id().clone();
    let older = prep
        .log_text("older-bytes", "seed/older.txt")
        .await
        .expect("older publishes");
    let newer = prep
        .log_text("newer-bytes", "seed/newer.txt")
        .await
        .expect("newer publishes");
    prep.end(RunStatus::Finished).await.expect("prep ends");
    let prep_artifacts = artifacts_until(&experiments, &prep_id, |items| items.len() == 2).await;
    let storage_for = |logical: &str| -> String {
        prep_artifacts
            .iter()
            .find_map(|artifact| match artifact {
                RunArtifact::File {
                    path, storage_path, ..
                } if path == logical => Some(storage_path.clone()),
                _ => None,
            })
            .expect("prepublished storage_path")
    };
    let older_storage = storage_for("seed/older.txt");
    let newer_storage = storage_for("seed/newer.txt");

    // Attach [newer, older] (reverse publication order) at one logical path
    // in a single batch so both share run_sequence and differ by record_ordinal.
    let run = trial(&experiments, "ordinal_history", "reverse-batch").await;
    let run_id = run.run_id().clone();
    let batch: RecordRunRequest = serde_json::from_value(serde_json::json!({
        "idempotency_key": uuid::Uuid::now_v7(),
        "artifacts": [
            {
                "kind": "file",
                "path": "plots/curve.txt",
                "storage_path": newer_storage,
            },
            {
                "kind": "file",
                "path": "plots/curve.txt",
                "storage_path": older_storage,
            },
        ],
    }))
    .expect("valid reverse-order batch");
    experiments
        .record(&run_id, &batch)
        .await
        .expect("batch records");
    run.end(RunStatus::Finished).await.expect("run ends");
    let _ = read_until(&experiments, &run_id, |record| {
        record.summary.status == RunStatus::Finished
    })
    .await;

    // Current view selects the last attachment (older).
    let current = artifacts_until(&experiments, &run_id, |items| !items.is_empty()).await;
    assert_eq!(current.len(), 1, "one current artifact: {current:?}");
    assert!(
        matches!(
            &current[0],
            RunArtifact::File { path, storage_path, current: true, .. }
                if path == "plots/curve.txt" && storage_path == &older_storage
        ),
        "last attachment in batch must be current: {current:?}"
    );

    // History pagination with limit=1 preserves both in (run_sequence, record_ordinal) order.
    let mut history = Vec::new();
    let mut cursor = None;
    loop {
        let page = experiments
            .list_artifacts(
                &run_id,
                &RunArtifactsQuery {
                    history: true,
                    limit: Some(1),
                    cursor,
                    ..RunArtifactsQuery::default()
                },
            )
            .await
            .expect("history page reads");
        assert!(page.items.len() <= 1);
        history.extend(page.items);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    let observed: Vec<(&str, bool)> = history
        .iter()
        .filter_map(|artifact| match artifact {
            RunArtifact::File {
                storage_path,
                current,
                ..
            } => Some((storage_path.as_str(), *current)),
            RunArtifact::Table { .. } => None,
        })
        .collect();
    assert_eq!(
        observed,
        [
            (newer_storage.as_str(), false),
            (older_storage.as_str(), true),
        ],
        "history pagination preserves both snapshots by (run_sequence, record_ordinal): {history:?}"
    );

    // Downloading current resolves to older-bytes; selecting newer resolves to newer-bytes.
    let work = tempfile::tempdir().expect("tempdir");
    let current_dir = work.path().join("current");
    experiments
        .download_artifact(&run_id, "plots/curve.txt", &current_dir, None)
        .await
        .expect("current downloads");
    assert_eq!(
        std::fs::read_to_string(current_dir.join("older.txt")).expect("reads"),
        "older-bytes"
    );
    let earlier_dir = work.path().join("earlier");
    experiments
        .download_artifact(&run_id, "plots/curve.txt", &earlier_dir, Some(&newer))
        .await
        .expect("explicit newer downloads");
    assert_eq!(
        std::fs::read_to_string(earlier_dir.join("newer.txt")).expect("reads"),
        "newer-bytes"
    );
    let _ = older;
    deployment.shutdown().await;
}
