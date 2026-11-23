//! Experiment tracking reads over published tracking data.
//!
//! Records two Experiments through the SDK, sealing each Run's rows as their
//! own hot Parquet files, and reads them back through every tracking read:
//! Run discovery and selection, metric search and top-N, Run readback,
//! metric history and hardware sample pages, populated Card associations,
//! complete-only search and native table outputs.
//! Each selective read is paired with a broad control over the same data and
//! must return its exact answer while scanning less of it.

use std::sync::Arc;
use std::time::Duration;

use arrow::array::{Float64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use chrono::{DateTime, TimeDelta, Utc};
use vala_bifrost_redux::forge::ForgeConfig;
use wyrd_client::bifrost::{Bifrost, BifrostOptions, QueryParam};
use wyrd_client::experiments::{
    CardAssociation, CardRole, Comparison, ExperimentRun, ExperimentSelector, Experiments,
    HardwareMeasurement, HardwareScope, Metric, MetricHistoryQuery, MetricPredicate, Parameter,
    ParameterValue, RecordRunRequest, Recording, RunId, RunQuery, RunRecord, RunSort, RunStatus,
    SortDirection, StartRun,
};
use wyrd_spec::reference::CardRef;
use wyrd_testing::WyrdTestServer;
use wyrd_testing::bifrost::{BifrostClusterSpec, WyrdTestCluster};

use crate::support::{JourneyError, client, run_rows, sum_metric, wait_for_spans};

/// The bounded hardware chart query: one exact Experiment, Run and
/// measurement from a lower bound, continued after the last page's
/// observation time, sequence and ordinal.
const HARDWARE_PAGE: &str = "SELECT CAST(observed_at AS BIGINT) AS observed_micros, value, \
        producer_id, resource_key, run_sequence, record_ordinal \
   FROM bifrost.experiments.hardware \
  WHERE experiment_card_uid = $1 AND run_id = $2 AND name = $3 \
    AND CAST(observed_at AS BIGINT) >= $4 \
    AND (CAST(observed_at AS BIGINT) > $5 \
         OR (CAST(observed_at AS BIGINT) = $5 AND (run_sequence > $6 \
             OR (run_sequence = $6 AND record_ordinal > $7)))) \
  ORDER BY observed_at, run_sequence, record_ordinal LIMIT 2";

/// The association readback's projection, as the Run read selects it.
const ASSOCIATION_COLUMNS: &str = "card_uid, card_kind, card_name, card_version, role, context, \
        logical_path, run_sequence, record_ordinal, wyrd_ingested_at";

/// One hardware sample as the chart query pages it.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Sample {
    /// Observation time, in microseconds.
    observed_micros: i64,
    /// Measured value.
    value: f64,
    /// Producer that sampled it.
    producer_id: String,
    /// Resource it measures, when narrower than the host.
    resource_key: Option<String>,
    /// Recording sequence, the first continuation tiebreak.
    run_sequence: i64,
    /// Position within the recording, the second.
    record_ordinal: i64,
}

/// Records hardware samples for `run` through the plain recording request:
/// `(producer, measurement, resource, value, minute of day(1))`.
///
/// # Errors
/// Returns the recording error.
async fn sample(
    experiments: &Experiments,
    run: &ExperimentRun,
    samples: &[(&str, &str, Option<&str>, f64, i64)],
) -> Result<(), JourneyError> {
    let mut request: RecordRunRequest =
        serde_json::from_value(serde_json::json!({ "idempotency_key": uuid::Uuid::now_v7() }))?;
    request.hardware_measurements = samples
        .iter()
        .map(
            |&(producer, name, resource, value, minute)| HardwareMeasurement {
                producer_id: producer.to_owned(),
                name: name.to_owned(),
                value,
                observed_at: day(1) + TimeDelta::minutes(minute),
                unit: "ratio".to_owned(),
                scope: if resource.is_some() {
                    HardwareScope::Core
                } else {
                    HardwareScope::Host
                },
                resource_key: resource.map(str::to_owned),
                sample_interval_ms: Some(60_000),
            },
        )
        .collect();
    experiments.record(run.run_id(), &request).await?;
    Ok(())
}

/// An input association of `card` for `context`.
fn input(card: &CardRef, context: &str) -> CardAssociation {
    CardAssociation {
        card: card.clone(),
        role: CardRole::Input,
        context: Some(context.to_owned()),
        path: None,
    }
}

/// How long a finished Run may take to read back complete.
const VISIBLE: Duration = Duration::from_secs(60);

/// The Oracle work one read recorded, summed over every query it ran.
#[derive(Debug, Clone, Copy)]
struct Work {
    /// Parquet files opened.
    files: f64,
    /// Row groups excluded by statistics or Bloom filters.
    row_groups_pruned: f64,
    /// Parquet rows decoded.
    rows: f64,
    /// Parquet bytes read.
    bytes: f64,
}

impl Work {
    /// Runs `read` and returns its answer with the Oracle work it caused.
    ///
    /// # Errors
    /// Returns the read's error, or a telemetry error.
    async fn of<T>(
        cluster: &WyrdTestCluster,
        read: impl Future<Output = Result<T, JourneyError>>,
    ) -> Result<(T, Self), JourneyError> {
        let telemetry = cluster.telemetry();
        let checkpoint = telemetry.checkpoint().map_err(|error| error.to_string())?;
        let answer = read.await?;
        wait_for_spans(telemetry, &checkpoint, &["bifrost.oracle.stream"]).await?;
        let delta = telemetry
            .delta_since(&checkpoint)
            .map_err(|error| error.to_string())?;
        Ok((
            answer,
            Self {
                files: sum_metric(&delta, "oracle_query_files_scanned_total"),
                row_groups_pruned: sum_metric(&delta, "oracle_query_row_groups_pruned_total"),
                rows: sum_metric(&delta, "oracle_query_rows_scanned_total"),
                bytes: sum_metric(&delta, "oracle_query_bytes_scanned_total"),
            },
        ))
    }
}

/// Requires `selective` to exclude storage `broad` reads, by opening
/// fewer files or pruning more row groups, and to decode fewer rows, and
/// fewer bytes when both read the same columns.
///
/// # Errors
/// Returns an error naming the read when it scanned no less.
fn scans_less(
    read: &str,
    selective: Work,
    broad: Work,
    same_columns: bool,
) -> Result<(), JourneyError> {
    eprintln!("tracking read `{read}`: selective {selective:?}, broad {broad:?}");
    let excluded =
        selective.files < broad.files || selective.row_groups_pruned > broad.row_groups_pruned;
    if !excluded || selective.rows >= broad.rows || (same_columns && selective.bytes >= broad.bytes)
    {
        return Err(format!("{read}: {selective:?} scanned no less than {broad:?}").into());
    }
    Ok(())
}

/// The first microsecond of the UTC day `days` before today.
fn day(days: i64) -> DateTime<Utc> {
    let today = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight exists")
        .and_utc();
    today - TimeDelta::days(days)
}

/// A batch of predicted labels and scores, the shape every output takes.
///
/// # Errors
/// Returns the Arrow error when the columns do not form a batch.
fn predictions(rows: &[(&str, f64)]) -> Result<RecordBatch, JourneyError> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("label", DataType::Utf8, false),
        Field::new("score", DataType::Float64, false),
    ]));
    let labels = StringArray::from_iter_values(rows.iter().map(|(label, _)| *label));
    let scores = Float64Array::from_iter_values(rows.iter().map(|(_, score)| *score));
    Ok(RecordBatch::try_new(
        schema,
        vec![Arc::new(labels), Arc::new(scores)],
    )?)
}

/// Records one finished trial of `experiment` and seals its rows.
///
/// The trial fixes `max_depth`, records `auc` once per step on each of
/// three days, `loss` once, and appends `outputs` to its `predictions`
/// table output. Every row it recorded is sealed in its own hot files
/// before this returns.
///
/// # Errors
/// Returns the recording, end or flush error.
async fn trial(
    experiments: &Experiments,
    experiment: &str,
    (auc, loss, depth): (f64, f64, i64),
    outputs: &[(&str, f64)],
) -> Result<ExperimentRun, JourneyError> {
    let run = experiments
        .start_run(
            StartRun::builder(experiment)
                .run_name(format!("{experiment}-{auc}"))
                .build()?,
        )
        .await?;
    run.log_parameter(Parameter::new("max_depth", ParameterValue::Int(depth))?)?;
    let mut metrics = Vec::new();
    for step in 0..6 {
        let observed = day(3 - step / 2) + TimeDelta::hours(step);
        // The latest step carries the Run's score; earlier steps trail it.
        let value = auc - 0.01 * f64::from(u8::try_from(5 - step)?);
        metrics.push(
            Metric::new("auc", value)?
                .with_step(step)?
                .with_timestamp(observed),
        );
    }
    metrics.push(
        Metric::new("loss", loss)?
            .with_step(5)?
            .with_timestamp(day(1)),
    );
    run.log_metrics(&metrics)?;
    run.log_table("predictions", &predictions(outputs)?, None)
        .await?;
    Ok(run)
}

/// Ends `run` finished and seals every row it recorded.
///
/// # Errors
/// Returns the end or flush error.
async fn finish(server: &WyrdTestServer, run: ExperimentRun) -> Result<RunId, JourneyError> {
    let run_id = run.run_id().clone();
    run.end(RunStatus::Finished).await?;
    server.flush_bifrost().await?;
    Ok(run_id)
}

/// Reads `run_id` until its recording is complete.
///
/// # Errors
/// Returns the read error, or an error when it never completes.
async fn complete(experiments: &Experiments, run_id: &RunId) -> Result<RunRecord, JourneyError> {
    let deadline = tokio::time::Instant::now() + VISIBLE;
    loop {
        let record = experiments.get_run(run_id).await?;
        if record.summary.recording == Recording::Complete {
            return Ok(record);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("Run {run_id} never completed: {record:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The Run names a search returned, in order.
///
/// # Errors
/// Returns the search error.
async fn names(experiments: &Experiments, query: &RunQuery) -> Result<Vec<String>, JourneyError> {
    Ok(experiments
        .search_runs(query)
        .await?
        .items
        .into_iter()
        .filter_map(|run| run.run_name)
        .collect())
}

/// Every tracking read returns its exact answer over published files and
/// scans less than its broad control: one Experiment or Run narrows
/// discovery, search, readback and output reads to its own files, and an
/// observation bound narrows a metric history to its days.
///
/// Live rows are not part of this cut: every row is sealed before any read,
/// so the scanned rows and bytes are physical Parquet facts.
///
/// # Errors
/// Returns a cluster, recording or read error, or the first read whose
/// answer or scanned work differs from the story.
#[tokio::test]
#[ignore = "requires the serialized Postgres-backed Oracle journey lane"]
async fn tracking_reads_scan_only_their_experiment_and_runs() -> Result<(), JourneyError> {
    // Promotion is parked before its commit, so every sealed file stays hot
    // and the cut is measured exactly as Scribe sealed it.
    let cluster = WyrdTestCluster::start_spec_with_forge_config_and_completion_observer(
        BifrostClusterSpec::one_mixed(),
        ForgeConfig::default(),
        false,
        true,
    )
    .await?;
    let promotion = cluster
        .commit_uncertainty_catalog()
        .ok_or("the pod wraps its Forge catalog in the commit seam")?;
    promotion.pause_before_commit();
    let server = cluster
        .server(0)
        .ok_or("the one-pod cluster runs one server")?;
    let reader = client(server, "tracking-reader").await?;
    let experiments = reader.experiments();

    // Noise is another Experiment with a better score, so every broad read
    // must find it, and an irrelevant series no read asks for; each Run's
    // rows seal as their own files.
    let noise = trial(
        &experiments,
        "scan-noise",
        (0.99, 0.01, 8),
        &[("x", 0.5), ("y", 0.6), ("z", 0.7)],
    )
    .await?;
    let gradient = (0..100)
        .map(|step| Metric::new("noise.gradient", 0.1)?.with_step(step))
        .collect::<Result<Vec<_>, _>>()?;
    noise.log_metrics(&gradient)?;
    let noise_card = noise.experiment_ref().clone();
    noise.log_card(input(&noise_card, "noise"))?;
    let noisy: Vec<_> = (0..20)
        .map(|minute| ("noise-sampler", "cpu.utilization", None, 0.9, minute))
        .collect();
    sample(&experiments, &noise, &noisy).await?;
    let noise = finish(server, noise).await?;
    let best = trial(
        &experiments,
        "scan-target",
        (0.9, 0.2, 8),
        &[("a", 0.1), ("b", 0.2)],
    )
    .await?;
    let empty = best.log_table("rejected", &predictions(&[])?, None).await?;
    let target_card = best.experiment_ref().clone();
    best.log_card(input(&noise_card, "baseline"))?;
    best.log_card(input(&target_card, "reference"))?;
    // Two producers, a core resource beside the host, a time tie broken by
    // recorded position, and a second measurement no page asks for.
    sample(
        &experiments,
        &best,
        &[
            ("host-sampler", "cpu.utilization", None, 0.25, 0),
            ("host-sampler", "cpu.utilization", None, 0.5, 1),
            ("core-sampler", "cpu.utilization", Some("core-1"), 0.75, 1),
            ("host-sampler", "cpu.utilization", None, 0.125, 5),
            ("host-sampler", "memory.used", None, 0.5, 5),
        ],
    )
    .await?;
    let best_experiment = target_card
        .uid
        .as_ref()
        .ok_or("an exact Experiment")?
        .to_string();
    let best = finish(server, best).await?;
    let other = trial(&experiments, "scan-target", (0.4, 0.1, 4), &[("c", 0.3)]).await?;
    other.log_card(input(&noise_card, "other"))?;
    let others: Vec<_> = (0..10)
        .map(|minute| ("other-sampler", "cpu.utilization", None, 0.3, minute))
        .collect();
    sample(&experiments, &other, &others).await?;
    let other = finish(server, other).await?;
    for run in [&noise, &best, &other] {
        complete(&experiments, run).await?;
    }
    cluster.refresh_oracle_snapshots().await?;
    let target = Some(ExperimentSelector::Name("scan-target".parse()?));

    // Discovery: the exact Experiment scans its own files; supplied Runs
    // narrow a cross-Experiment search.
    let (found, selective) = Work::of(
        &cluster,
        names(
            &experiments,
            &RunQuery {
                experiment: target.clone(),
                sort: Some(RunSort::Metric {
                    name: "auc".to_owned(),
                    direction: SortDirection::Desc,
                }),
                ..RunQuery::default()
            },
        ),
    )
    .await?;
    assert_eq!(found, ["scan-target-0.9", "scan-target-0.4"]);
    let (found, broad) = Work::of(
        &cluster,
        names(
            &experiments,
            &RunQuery {
                sort: Some(RunSort::Metric {
                    name: "auc".to_owned(),
                    direction: SortDirection::Desc,
                }),
                ..RunQuery::default()
            },
        ),
    )
    .await?;
    assert_eq!(
        found,
        ["scan-noise-0.99", "scan-target-0.9", "scan-target-0.4"]
    );
    scans_less("Experiment discovery", selective, broad, true)?;
    let (found, chosen) = Work::of(
        &cluster,
        names(
            &experiments,
            &RunQuery {
                run_ids: vec![other.clone()],
                ..RunQuery::default()
            },
        ),
    )
    .await?;
    assert_eq!(found, ["scan-target-0.4"]);
    scans_less("supplied Run selection", chosen, broad, true)?;

    // Search and top-N: a metric predicate, a parameter filter and a metric
    // order over the exact Experiment.
    let ranked = RunQuery {
        experiment: target.clone(),
        metrics: vec![MetricPredicate {
            name: "auc".to_owned(),
            op: Comparison::Gt,
            value: 0.5,
        }],
        parameters: [("max_depth".to_owned(), ParameterValue::Int(8))]
            .into_iter()
            .collect(),
        sort: Some(RunSort::Metric {
            name: "loss".to_owned(),
            direction: SortDirection::Asc,
        }),
        limit: Some(1),
        ..RunQuery::default()
    };
    let (found, selective) = Work::of(&cluster, names(&experiments, &ranked)).await?;
    assert_eq!(found, ["scan-target-0.9"]);
    let (found, broad) = Work::of(
        &cluster,
        names(
            &experiments,
            &RunQuery {
                experiment: None,
                ..ranked.clone()
            },
        ),
    )
    .await?;
    assert_eq!(found, ["scan-noise-0.99"]);
    scans_less("metric search and top-N", selective, broad, true)?;

    // Readback: one Run hydrates from its own files.
    let (record, selective) =
        Work::of(&cluster, async { Ok(experiments.get_run(&best).await?) }).await?;
    assert_eq!(record.summary.recording, Recording::Complete);
    assert_eq!(
        record.summary.parameters.get("max_depth"),
        Some(&ParameterValue::Int(8))
    );
    let mut latest: Vec<(String, f64, i64)> = record
        .summary
        .metrics
        .iter()
        .map(|point| (point.name.clone(), point.value, point.step))
        .collect();
    latest.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        latest,
        [("auc".to_owned(), 0.9, 5), ("loss".to_owned(), 0.2, 5)]
    );
    let mut cards: Vec<(String, Option<String>)> = record
        .cards
        .iter()
        .map(|card| (card.card.name.to_string(), card.context.clone()))
        .collect();
    cards.sort();
    assert_eq!(
        cards,
        [
            ("scan-noise".to_owned(), Some("baseline".to_owned())),
            ("scan-target".to_owned(), Some("reference".to_owned()))
        ]
    );
    assert_eq!(
        record.hardware.measurements,
        ["cpu.utilization", "memory.used"]
    );
    let mut outputs: Vec<(String, Option<i64>)> = record
        .table_outputs
        .iter()
        .map(|output| (output.name.clone(), output.expected_rows))
        .collect();
    outputs.sort();
    assert_eq!(
        outputs,
        [
            ("predictions".to_owned(), Some(2)),
            ("rejected".to_owned(), Some(0))
        ]
    );
    // The control reads every row the readback's tables hold once; the
    // readback reads several of them more than once and still decodes less.
    let table = record
        .table_outputs
        .iter()
        .find(|output| output.name == "predictions")
        .ok_or("the output is discovered")?
        .table_name
        .clone();
    let everything = ["runs", "parameters", "metrics", "hardware", "associations"]
        .map(|kind| format!("SELECT run_id FROM bifrost.experiments.{kind}"))
        .join(" UNION ALL ");
    let (_, broad) = Work::of(&cluster, async {
        run_rows(
            &reader,
            &format!("{everything} UNION ALL SELECT run_id FROM {table}"),
        )
        .await
    })
    .await?;
    scans_less("Run readback", selective, broad, false)?;

    // Associations alone: the readback's association query for one Run
    // reads its own rows of the populated table, against the whole table.
    let (rows, selective) = Work::of(&cluster, async {
        Ok(run_rows(
            &reader,
            &format!(
                "SELECT {ASSOCIATION_COLUMNS} FROM bifrost.experiments.associations \
                 WHERE run_id = '{best}' ORDER BY context"
            ),
        )
        .await?
        .1)
    })
    .await?;
    let linked: Vec<(&str, &str, &str)> = rows
        .iter()
        .map(|row| (row[2].as_str(), row[4].as_str(), row[5].as_str()))
        .collect();
    assert_eq!(
        linked,
        [
            ("scan-noise", "input", "baseline"),
            ("scan-target", "input", "reference")
        ]
    );
    let (rows, broad) = Work::of(&cluster, async {
        Ok(run_rows(
            &reader,
            &format!("SELECT {ASSOCIATION_COLUMNS} FROM bifrost.experiments.associations"),
        )
        .await?
        .1)
    })
    .await?;
    assert_eq!(rows.len(), 4, "{rows:?}");
    scans_less("association readback", selective, broad, true)?;

    // Hardware samples alone: exact two-row pages of one Run's measurement
    // keep each producer and resource and continue after the last sample.
    let bifrost = Bifrost::connect_with(&reader, BifrostOptions::default()).await?;
    let page = |after: (i64, i64, i64), run: Option<&RunId>| {
        let bifrost = &bifrost;
        let (sql, params) = match run {
            Some(run) => (
                HARDWARE_PAGE.to_owned(),
                vec![
                    QueryParam::String(best_experiment.clone()),
                    QueryParam::String(run.to_string()),
                ],
            ),
            // The broad control drops only the Experiment and Run.
            None => (
                HARDWARE_PAGE.replace(
                    "experiment_card_uid = $1 AND run_id = $2 AND ",
                    "$1 = $2 AND ",
                ),
                vec![
                    QueryParam::String(String::new()),
                    QueryParam::String(String::new()),
                ],
            ),
        };
        let mut params = params;
        params.extend([
            QueryParam::String("cpu.utilization".to_owned()),
            QueryParam::Int(day(1).timestamp_micros()),
            QueryParam::Int(after.0),
            QueryParam::Int(after.1),
            QueryParam::Int(after.2),
        ]);
        async move { Ok::<Vec<Sample>, JourneyError>(bifrost.sql_as(&sql, &params).await?) }
    };
    let start = (i64::MIN, -1, -1);
    let (first, selective) = Work::of(&cluster, page(start, Some(&best))).await?;
    let (_, broad) = Work::of(&cluster, page(start, None)).await?;
    scans_less("hardware sample page", selective, broad, true)?;
    let mut charted = Vec::new();
    let mut next = first;
    while let Some(last) = next.last() {
        let after = (last.observed_micros, last.run_sequence, last.record_ordinal);
        charted.extend(next);
        next = page(after, Some(&best)).await?;
    }
    let minute = |minutes| (day(1) + TimeDelta::minutes(minutes)).timestamp_micros();
    assert_eq!(
        charted
            .iter()
            .map(|sample| (
                sample.observed_micros,
                sample.producer_id.as_str(),
                sample.resource_key.as_deref(),
                sample.value
            ))
            .collect::<Vec<_>>(),
        [
            (minute(0), "host-sampler", None, 0.25),
            (minute(1), "host-sampler", None, 0.5),
            (minute(1), "core-sampler", Some("core-1"), 0.75),
            (minute(5), "host-sampler", None, 0.125),
        ]
    );

    // Metric history: an observation bound reads only its day.
    let (page, selective) = Work::of(&cluster, async {
        Ok(experiments
            .get_metric_history(
                &best,
                "auc",
                &MetricHistoryQuery {
                    observed_from: Some(day(2)),
                    observed_before: Some(day(1)),
                    ..MetricHistoryQuery::default()
                },
            )
            .await?)
    })
    .await?;
    assert_eq!(
        page.items
            .iter()
            .map(|point| point.step)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    let (page, broad) = Work::of(&cluster, async {
        Ok(experiments
            .get_metric_history(&best, "auc", &MetricHistoryQuery::default())
            .await?)
    })
    .await?;
    assert_eq!(
        page.items
            .iter()
            .map(|point| point.step)
            .collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 5]
    );
    scans_less("bounded metric history", selective, broad, true)?;

    // Native outputs: one Run's rows read through its identity; the empty
    // output reads empty.
    let (rows, selective) = Work::of(&cluster, async {
        Ok(run_rows(
            &reader,
            &format!("SELECT label FROM {table} WHERE run_id = '{best}' ORDER BY label"),
        )
        .await?
        .1)
    })
    .await?;
    assert_eq!(rows, [["a"], ["b"]]);
    let (rows, broad) = Work::of(&cluster, async {
        Ok(run_rows(
            &reader,
            &format!("SELECT label FROM {table} ORDER BY label"),
        )
        .await?
        .1)
    })
    .await?;
    // The other Experiment's rows live in its own output table.
    assert_eq!(rows, [["a"], ["b"], ["c"]]);
    scans_less("native output by Run", selective, broad, true)?;
    let (_, rows) = run_rows(
        &reader,
        &format!(
            "SELECT label FROM {} WHERE run_id = '{best}'",
            empty.table_name
        ),
    )
    .await?;
    assert!(rows.is_empty(), "{rows:?}");

    // A running Run's unsealed observation answers from live rows: its
    // history is exact while no sealed row group of another Run is decoded.
    let live = experiments
        .start_run(StartRun::builder("scan-target").run_name("live").build()?)
        .await?;
    live.log_metric(Metric::new("auc", 0.5)?.with_timestamp(day(0)))?;
    let deadline = tokio::time::Instant::now() + VISIBLE;
    while experiments
        .get_metric_history(live.run_id(), "auc", &MetricHistoryQuery::default())
        .await?
        .items
        .is_empty()
    {
        if tokio::time::Instant::now() >= deadline {
            return Err("the live observation never became visible".into());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (page, unsealed) = Work::of(&cluster, async {
        Ok(experiments
            .get_metric_history(live.run_id(), "auc", &MetricHistoryQuery::default())
            .await?)
    })
    .await?;
    eprintln!("tracking read `live metric history`: {unsealed:?}");
    assert_eq!(
        page.items
            .iter()
            .map(|point| point.value)
            .collect::<Vec<_>>(),
        [0.5]
    );
    assert_eq!(page.recording, Recording::Pending);
    if unsealed.rows > 0.0 || unsealed.row_groups_pruned <= 0.0 {
        return Err(format!("live metric history decoded sealed rows: {unsealed:?}").into());
    }
    Ok(())
}
