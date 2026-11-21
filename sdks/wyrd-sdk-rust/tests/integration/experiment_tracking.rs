//! A scientist records trials of an Experiment and reads them back: each
//! start is one fresh Run, values queue locally and arrive in the
//! background, and only `end` closes a Run.

use std::time::Duration;

use wyrd_ai::cards::{CardKind, CardSelector, Cards};
use wyrd_ai::experiments::{
    CardAssociation, CardRole, ExperimentRun, Experiments, Metric, MetricHistoryQuery, MetricPoint,
    Page, Parameter, ParameterValue, Recording, RunArtifactsQuery, RunId, RunRecord, RunStatus,
    StartRun,
};
use wyrd_ai::verify::{Artifact, Data, Model};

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
        let history = experiments
            .get_metric_history(run_id, metric, &MetricHistoryQuery::default())
            .await
            .expect("the history reads");
        if history.items.len() >= points {
            return history;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "Run {run_id} never showed {points} observations of {metric}: {history:?}"
        );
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
    let experiments = tracking(&deployment).await;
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
    assert_eq!(first.recording, Recording::Pending, "the Run is still open");
    assert_eq!(first.items.len(), 1);
    let running = experiments.get_run(&run_id).await.expect("the Run reads");
    assert_eq!(running.summary.status, RunStatus::Running);
    assert_eq!(running.summary.recording, Recording::Pending);

    // A later step, an earlier step logged late, and two more samples of the
    // largest step, the second of them observed before the first.
    run.log_metrics([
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
    assert_eq!(latest.summary.recording, Recording::Pending);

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
    let experiments = tracking(&deployment).await;
    let weights = deployment
        .cards()
        .await
        .declare(
            Artifact::new("churn-weights", None)
                .artifact_kind("document")
                .content_type("application/pdf"),
        )
        .await
        .expect("an Artifact declares")
        .root;
    let start = StartRun::builder("churn_prediction")
        .run_name("interrupted")
        .description("first attempt")
        .label("team", "growth")
        .build()
        .expect("the start is valid");
    let run = experiments.start_run(start).await.expect("the Run starts");
    let run_id = run.run_id().clone();
    run.log_parameter(Parameter::new("max_depth", 8_i64).expect("valid"))
        .expect("the parameter queues");
    run.log_card(CardAssociation {
        card: weights.clone(),
        role: CardRole::Output,
        context: None,
        path: Some("model/weights".to_owned()),
    })
    .expect("the output queues");
    run.log_metric(sample("auc", 0.8, 1))
        .expect("the sample queues");
    history_until(&experiments, &run_id, "auc", 1).await;

    // The first writer stops without ending: nothing claims success.
    drop(run);
    let stopped = experiments.get_run(&run_id).await.expect("the Run reads");
    assert_eq!(stopped.summary.status, RunStatus::Running);
    assert_eq!(stopped.summary.ended_at, None);

    let resumed = experiments
        .resume_run(&run_id)
        .await
        .expect("the Run resumes");
    assert_eq!(resumed.run_id(), &run_id);
    let kept = read_until(&experiments, &run_id, |record| {
        record.summary.parameters.contains_key("max_depth") && !record.cards.is_empty()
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
    let outputs = experiments
        .list_artifacts(&run_id, &RunArtifactsQuery::default())
        .await
        .expect("the outputs read");
    let [output] = outputs.items.as_slice() else {
        panic!("one output is recorded: {:?}", outputs.items);
    };
    assert_eq!(output.path, "model/weights");
    assert_eq!(
        (&output.card.name, &output.card.version),
        (&weights.name, &weights.version)
    );
    assert!(output.current);

    // Handles for the transitions that follow the first end. Only one of
    // them records at a time.
    let again = experiments.resume_run(&run_id).await.expect("resumes");
    let other = experiments.resume_run(&run_id).await.expect("resumes");
    let late = experiments.resume_run(&run_id).await.expect("resumes");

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
        .resume_run(&run_id)
        .await
        .expect_err("an ended Run does not resume");
    assert_eq!(refused.code(), "WYRD_EXPERIMENT_409_RUN_CLOSED");
    let missing = experiments
        .resume_run(&RunId::new())
        .await
        .expect_err("an unknown Run does not resume");
    assert_eq!(missing.code(), "WYRD_EXPERIMENT_404_RUN_NOT_FOUND");

    let record = read_until(&experiments, &run_id, |record| {
        record.summary.recording == Recording::Complete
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
            record.summary.recording == Recording::Complete
        })
        .await;
        assert_eq!(record.summary.status, status);
    }
}

/// Typed records at the edges of their ranges and with exact Model and Data
/// context are recorded as logged; malformed records never queue; a context
/// the Run has not associated and another value of a fixed parameter are
/// refused without changing what was recorded.
///
/// # Panics
/// Panics when a record is accepted or refused other than as specified.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn refused_records_leave_history_unchanged() {
    let deployment = Deployment::start().await;
    let experiments = tracking(&deployment).await;
    let cards = deployment.cards().await;
    let model = cards
        .declare(
            Model::new("churn-model", None)
                .interface(serde_json::json!({"kind": "Custom", "meta": {"framework_version": "0.1.0", "loader_module": "assistant", "loader_class": "LatencyModel", "extra": {}}}))
                .task_type("Other")
                .signature(serde_json::json!({"inputs": [{"name": "latency", "dtype": "float64"}], "outputs": [{"name": "score", "dtype": "float64"}]})),
        )
        .await
        .expect("a Model declares")
        .root;
    let data = cards
        .declare(
            Data::new("churn-holdout", None)
                .interface(serde_json::json!({"kind": "Parquet", "meta": {"compression": "Snappy"}}))
                .schema(serde_json::json!({"columns": [{"name": "latency", "dtype": "float64"}]}))
                .stats(serde_json::json!({"row_count": 1, "col_count": 1, "byte_count": 1, "sha256": "c4f7700b380aff2662e88d034154d1890c33d3c12c8dda1a0ca9481f43bb9906"})),
        )
        .await
        .expect("a Data declares")
        .root;
    let exact = |card: &wyrd_ai::cards::CardRef| wyrd_ai::cards::CardRef {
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
        Metric::new("auc", 1.0)
            .and_then(|metric| metric.with_model(exact(&data)))
            .err(),
        Metric::new("auc", 1.0)
            .and_then(|metric| metric.with_data(exact(&model)))
            .err(),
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
    run.log_parameters([
        Parameter::new("largest", i64::MAX).expect("valid"),
        Parameter::new("smallest", i64::MIN).expect("valid"),
        Parameter::new("rate", 0.25_f64).expect("valid"),
    ])
    .expect("the parameters queue");
    for (card, context) in [(&model, "candidate"), (&data, "evaluation")] {
        run.log_card(CardAssociation {
            card: exact(card),
            role: CardRole::Input,
            context: Some(context.to_owned()),
            path: None,
        })
        .expect("the association queues");
    }
    let scored = |value: f64, step: i64| {
        sample("auc", value, step)
            .with_model(exact(&model))
            .and_then(|metric| metric.with_data(exact(&data)))
            .expect("valid")
    };
    run.log_metrics([scored(0.7, 1), scored(0.7, 1), sample("auc", 0.1, i64::MAX)])
        .expect("the samples queue");
    let recorded = history_until(&experiments, &run_id, "auc", 3).await;
    assert_eq!(
        recorded.items.len(),
        3,
        "equal repeated samples stay distinct"
    );
    assert_eq!(recorded.items[2].step, i64::MAX);
    for point in &recorded.items[..2] {
        assert_eq!(
            point.model.as_ref().map(exact),
            Some(exact(&model)),
            "{:?}",
            recorded.items
        );
        assert_eq!(point.data.as_ref().map(exact), Some(exact(&data)));
    }
    assert_eq!(
        (&recorded.items[2].model, &recorded.items[2].data),
        (&None, &None)
    );
    let narrowed = experiments
        .get_metric_history(
            &run_id,
            "auc",
            &MetricHistoryQuery {
                model: Some(exact(&model).to_string()),
                ..MetricHistoryQuery::default()
            },
        )
        .await
        .expect("the narrowed history reads");
    assert_eq!(narrowed.items.len(), 2);

    // A context the Run never associated is refused by the server, whole.
    let stranger = wyrd_ai::cards::CardRef {
        version: "9.9.9".parse().expect("a version"),
        ..exact(&model)
    };
    run.log_metric(sample("auc", 0.5, 2).with_model(stranger).expect("valid"))
        .expect("the queue accepts locally");
    let unknown = run
        .end(RunStatus::Finished)
        .await
        .expect_err("an unassociated context is refused");
    assert_eq!(unknown.code(), "WYRD_EXPERIMENT_422_INVALID_INPUT");

    // After a resume, a fixed parameter keeps its first value.
    let resumed = experiments.resume_run(&run_id).await.expect("resumes");
    resumed
        .log_parameter(Parameter::new("largest", 1_i64).expect("valid"))
        .expect("the queue accepts locally");
    let conflict = resumed
        .end(RunStatus::Finished)
        .await
        .expect_err("another value of a fixed parameter is refused");
    assert_eq!(conflict.code(), "WYRD_EXPERIMENT_409_PARAMETER_CONFLICT");

    let resumed = experiments.resume_run(&run_id).await.expect("resumes");
    resumed
        .log_parameter(Parameter::new("largest", i64::MAX).expect("valid"))
        .expect("the same value queues");
    resumed
        .end(RunStatus::Finished)
        .await
        .expect("the Run ends");
    let record = read_until(&experiments, &run_id, |record| {
        record.summary.recording == Recording::Complete
    })
    .await;
    assert_eq!(
        record.summary.parameters,
        [
            ("largest".to_owned(), ParameterValue::Int(i64::MAX)),
            ("rate".to_owned(), ParameterValue::Float(0.25)),
            ("smallest".to_owned(), ParameterValue::Int(i64::MIN)),
        ]
        .into_iter()
        .collect()
    );
    let history = history_until(&experiments, &run_id, "auc", 3).await;
    assert_eq!(history.items.len(), 3, "refused records recorded nothing");
    assert_eq!(history.recording, Recording::Complete);
    assert_eq!(record.cards.len(), 2);
}
