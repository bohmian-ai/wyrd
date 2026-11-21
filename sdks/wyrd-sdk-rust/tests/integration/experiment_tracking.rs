//! A scientist records trials of an Experiment and reads them back: each
//! start is one fresh Run, values queue locally and arrive in the
//! background, and only `end` closes a Run.

use std::time::Duration;

use wyrd_ai::cards::{CardKind, CardSelector, Cards};
use wyrd_ai::experiments::{
    ExperimentRun, Experiments, Metric, MetricHistoryQuery, Parameter, ParameterValue, Recording,
    RunId, RunRecord, RunStatus, StartRun,
};

use crate::support::Deployment;

/// How long a read may take to show records the server accepted.
const VISIBLE: Duration = Duration::from_secs(60);

/// The administrator's tracking handle.
///
/// # Panics
/// Panics when the handle cannot connect.
async fn tracking(deployment: &Deployment) -> Experiments {
    Experiments::connect_with(&deployment.admin())
        .await
        .expect("handle connects")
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
        let record = experiments.get_run(run_id).await.expect("the Run reads");
        if ready(&record) {
            return record;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Run {run_id} never reached the expected state: {record:?}"
        );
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
    let experiments = tracking(&deployment).await;

    let run = trial(&experiments, "churn_prediction", "depth-8").await;
    let run_id = run.run_id().clone();
    let experiment = run.experiment_ref().clone();
    assert_eq!(experiment.kind, CardKind::Experiment);
    assert_eq!(experiment.name.as_str(), "churn_prediction");
    let started = experiments.get_run(&run_id).await.expect("the Run reads");
    assert_eq!(started.summary.status, RunStatus::Running);
    assert_eq!(started.summary.recording, Recording::Pending);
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
        record.summary.recording == Recording::Complete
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
    assert_eq!(history.recording, Recording::Complete);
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
    let experiments = tracking(&deployment).await;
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
        .resume_run(&unknown)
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
    let complete = |record: &RunRecord| record.summary.recording == Recording::Complete;
    let first_record = read_until(&experiments, &first_id, complete).await;
    let second_record = read_until(&experiments, &second_id, complete).await;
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
