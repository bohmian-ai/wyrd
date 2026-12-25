//! Unit tests of the recorded-Run history reads.

use chrono::TimeZone as _;
use datafusion::catalog::{
    CatalogProvider, MemoryCatalogProvider, MemorySchemaProvider, SchemaProvider,
};
use datafusion::datasource::MemTable;
use datafusion::prelude::SessionContext;
use datafusion::scalar::ScalarValue;

use super::*;

/// Second `second` of the fixture day.
fn at(second: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + second, 0)
        .single()
        .expect("a valid instant")
}

/// One observation to record: metric name, value, step, and the second
/// it was observed.
type Sample<'a> = (&'a str, f64, i64, i64);

/// The Experiment every fixture Run belongs to.
const EXPERIMENT: &str = "experiment-uid";

/// The six tracking tables as Bifrost holds them: every row is staged by
/// the production writer and gains the ingest time the catalog adds, and
/// every read runs a production query through the production decoder.
struct Warehouse {
    /// Rows by table name.
    tables: BTreeMap<&'static str, Vec<RecordBatch>>,
}

impl Warehouse {
    /// The six tables, empty.
    fn new() -> Self {
        let empty = Warehouse::operation(Uuid::nil(), 0);
        let mut warehouse = Self {
            tables: BTreeMap::new(),
        };
        let none = |_: &str| Ok(None);
        warehouse.hold(
            RunsTable::NAME,
            0,
            empty.batch::<RunsTable>(0, none).expect("rows"),
        );
        warehouse.hold(
            ParametersTable::NAME,
            0,
            empty.batch::<ParametersTable>(0, none).expect("rows"),
        );
        warehouse.hold(
            MetricsTable::NAME,
            0,
            empty.batch::<MetricsTable>(0, none).expect("rows"),
        );
        warehouse.hold(
            HardwareTable::NAME,
            0,
            empty.batch::<HardwareTable>(0, none).expect("rows"),
        );
        warehouse.hold(
            ArtifactsTable::NAME,
            0,
            empty.batch::<ArtifactsTable>(0, none).expect("rows"),
        );
        warehouse.hold(
            RunCardsTable::NAME,
            0,
            empty.batch::<RunCardsTable>(0, none).expect("rows"),
        );
        warehouse
    }

    /// Hold `staged` in `table`, ingested at second `second`.
    fn hold(&mut self, table: &'static str, second: i64, staged: RecordBatch) {
        let mut fields: Vec<Field> = staged
            .schema()
            .fields()
            .iter()
            .map(|field| field.as_ref().clone())
            .collect();
        let mut columns = staged.columns().to_vec();
        let ingested = instants(std::iter::repeat_n(Some(at(second)), staged.num_rows()));
        fields.push(Field::new(
            WYRD_INGESTED_AT,
            ingested.data_type().clone(),
            false,
        ));
        columns.push(ingested);
        let batch =
            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("a held batch");
        self.tables.entry(table).or_default().push(batch);
    }

    /// Operation `sequence` of Run `run`.
    fn operation(run: Uuid, sequence: i64) -> Operation<'static> {
        Operation {
            run_id: run,
            experiment_uid: EXPERIMENT,
            started_at: at(0),
            sequence,
        }
    }

    /// Record `revision` as operation `sequence` of `run`.
    fn revise(&mut self, run: Uuid, sequence: i64, revision: &Revision) {
        let staged = Self::operation(run, sequence)
            .revision(revision)
            .expect("the revision builds");
        self.hold(RunsTable::NAME, sequence, staged);
    }

    /// Record operation `sequence` of `run` fixing `parameters`.
    fn fix(&mut self, run: Uuid, sequence: i64, parameters: &[(&str, ParameterValue)]) {
        let parameters: Vec<Parameter> = parameters
            .iter()
            .map(|(name, value)| Parameter::new(*name, value.clone()).expect("a parameter"))
            .collect();
        let borrowed: Vec<&Parameter> = parameters.iter().collect();
        let staged = Self::operation(run, sequence)
            .parameters(&borrowed)
            .expect("the rows build");
        self.hold(ParametersTable::NAME, sequence, staged);
    }

    /// Record operation `sequence` of `run` observing `samples`.
    fn observe(&mut self, run: Uuid, sequence: i64, samples: &[Sample<'_>]) {
        let metrics: Vec<Metric> = samples
            .iter()
            .map(|(name, value, step, ..)| {
                Metric::new(*name, *value)
                    .and_then(|metric| metric.with_step(*step))
                    .expect("a valid metric")
            })
            .collect();
        let rows: Vec<MetricRow<'_>> = metrics
            .iter()
            .zip(samples)
            .map(|(metric, (.., observed))| MetricRow {
                metric,
                observed_at: at(*observed),
            })
            .collect();
        let staged = Self::operation(run, sequence)
            .metrics(&rows)
            .expect("the rows build");
        self.hold(MetricsTable::NAME, sequence, staged);
    }

    /// Record operation `sequence` of `run` linking registered `cards`.
    fn link_cards(&mut self, run: Uuid, sequence: i64, cards: &[&str]) {
        let rows: Vec<RunCardRow> = cards
            .iter()
            .map(|card| RunCardRow {
                card_uid: (*card).to_owned(),
                card_kind: "Model".to_owned(),
                card_name: (*card).to_owned(),
                card_version: "1.0.0".to_owned(),
                recorded_at: at(sequence),
            })
            .collect();
        let staged = Self::operation(run, sequence)
            .run_cards(&rows)
            .expect("the rows build");
        self.hold(RunCardsTable::NAME, sequence, staged);
    }

    /// Record operation `sequence` of `run` recording `artifacts`.
    fn record_artifacts(&mut self, run: Uuid, sequence: i64, artifacts: &[ArtifactRow]) {
        let staged = Self::operation(run, sequence)
            .artifacts(artifacts)
            .expect("the rows build");
        self.hold(ArtifactsTable::NAME, sequence, staged);
    }

    /// What `sql` answers over the held tables.
    ///
    /// # Panics
    /// Panics when the SQL does not plan or run.
    async fn answer(&self, (sql, binds): &(String, Binds)) -> Vec<RecordBatch> {
        let experiments = Arc::new(MemorySchemaProvider::new());
        for (name, batches) in &self.tables {
            let table =
                MemTable::try_new(batches[0].schema(), vec![batches.clone()]).expect("a table");
            experiments
                .register_table((*name).to_owned(), Arc::new(table))
                .expect("the table registers");
        }
        let catalog = Arc::new(MemoryCatalogProvider::new());
        catalog
            .register_schema(MetricsTable::NAMESPACE, experiments)
            .expect("the schema registers");
        let context = SessionContext::new();
        context.register_catalog("bifrost", catalog);
        let values: Vec<ScalarValue> = binds
            .0
            .iter()
            .map(|value| match value {
                QueryParam::Null => ScalarValue::Null,
                QueryParam::Bool(value) => ScalarValue::Boolean(Some(*value)),
                QueryParam::Int(value) => ScalarValue::Int64(Some(*value)),
                QueryParam::Float(value) => ScalarValue::Float64(Some(*value)),
                QueryParam::String(value) => ScalarValue::Utf8(Some(value.clone())),
            })
            .collect();
        context
            .sql(sql)
            .await
            .and_then(|frame| frame.with_param_values(values))
            .expect("the query plans")
            .collect()
            .await
            .expect("the query runs")
    }

    /// The observations `sql` selects, in the order the query returned
    /// them.
    async fn observations(&self, sql: &(String, Binds)) -> Vec<RecordedMetric> {
        let mut observations = Vec::new();
        for batch in &self.answer(sql).await {
            for row in 0..batch.num_rows() {
                observations.push(metric(batch, row).expect("an observation decodes"));
            }
        }
        observations
    }

    /// `run` as recorded, `None` when no revision of it is held.
    async fn recorded(&self, run: Uuid) -> Option<RecordedRun> {
        self.recorded_all(&[run]).await.pop()
    }

    /// `runs` as recorded.
    async fn recorded_all(&self, runs: &[Uuid]) -> Vec<RecordedRun> {
        let mut recorded = Vec::new();
        if runs.is_empty() {
            return recorded;
        }
        for batch in &self.answer(&HistoryReader::recorded_sql(runs)).await {
            for row in 0..batch.num_rows() {
                recorded.push(recorded_run(batch, row).expect("a Run decodes"));
            }
        }
        recorded
    }

    /// The Runs a search of the fixture Experiment selects that recorded
    /// `parameters` as their first values.
    async fn fixing(&self, parameters: &BTreeMap<String, ParameterValue>) -> Vec<Uuid> {
        let labels = Labels::new();
        let selection = Selection {
            experiment_uid: Some(EXPERIMENT),
            statuses: &[],
            parent: None,
            run_ids: &[],
            started: Interval::default(),
            ended: Interval::default(),
            observed: Interval::default(),
            labels: &labels,
            source: None,
            parameters,
            cards: Vec::new(),
            metrics: Vec::new(),
            order_by: OrderBy::Started,
            direction: SortDirection::Asc,
            after: None,
            limit: 10,
        };
        let mut selected = Vec::new();
        for batch in &self.answer(&HistoryReader::select_sql(&selection)).await {
            for row in 0..batch.num_rows() {
                selected.push(run(batch, row).expect("a Run id decodes"));
            }
        }
        selected
    }
}

/// A Run started at second `started`: running, or finished at
/// `closed_sequence`.
fn revision(started: i64, closed_sequence: Option<i64>) -> Revision {
    Revision {
        experiment_name: "experiment".to_owned(),
        experiment_version: "1.0.0".to_owned(),
        run_name: Some("trial".to_owned()),
        parent_run_id: None,
        status: if closed_sequence.is_some() {
            RunStatus::Finished
        } else {
            RunStatus::Running
        },
        started_at: at(started),
        ended_at: closed_sequence.map(|_| at(started + 60)),
        closed_sequence,
        recorded_at: at(started),
        description: None,
        labels: Labels::new(),
        source_repository_uid: None,
        source_repository_name: None,
        source_repository_version: None,
        source_commit: None,
        source_uri: None,
        source_dirty: None,
        hardware_enabled: false,
        hardware_limitations: Vec::new(),
    }
}

/// The highest-sequence revision of a Run is returned as recorded,
/// without completeness counts or table outputs.
///
/// # Panics
/// Panics when a revision does not round-trip or an older revision wins.
#[tokio::test]
async fn highest_sequence_revision_wins() {
    let run = Uuid::from_u128(1);
    let mut warehouse = Warehouse::new();
    let initial = revision(0, None);
    let ended = revision(0, Some(3));
    warehouse.revise(run, 0, &initial);
    warehouse.revise(run, 3, &ended);

    let recorded = warehouse.recorded(run).await.expect("the Run is recorded");
    assert_eq!(recorded.revision, ended);
}

/// Parameter reads and filters select the earliest recorded row per name
/// (lowest `run_sequence`).
///
/// # Panics
/// Panics when a later parameter row overrides the first value.
#[tokio::test]
async fn parameters_use_earliest_recorded_value() {
    let run = Uuid::from_u128(1);
    let mut warehouse = Warehouse::new();
    warehouse.revise(run, 0, &revision(0, None));
    warehouse.fix(run, 1, &[("depth", ParameterValue::Int(6))]);
    warehouse.fix(run, 2, &[("depth", ParameterValue::Int(99))]);

    let batches = warehouse
        .answer(&HistoryReader::parameters_sql(Scope::Runs(&[run])))
        .await;
    let mut params = BTreeMap::new();
    for batch in &batches {
        for row in 0..batch.num_rows() {
            params.insert(
                required(batch, "name", row).expect("name"),
                parameter(batch, row).expect("value"),
            );
        }
    }
    assert_eq!(params.get("depth"), Some(&ParameterValue::Int(6)));

    let first = BTreeMap::from([("depth".to_owned(), ParameterValue::Int(6))]);
    let second = BTreeMap::from([("depth".to_owned(), ParameterValue::Int(99))]);
    assert_eq!(warehouse.fixing(&first).await, [run]);
    assert!(warehouse.fixing(&second).await.is_empty());
}

/// Artifacts and run_cards round-trip through their dedicated tables,
/// scoped by `run_started_at`, preserving sequence and ordinal ties.
///
/// # Panics
/// Panics when recorded artifacts or cards do not round-trip.
#[tokio::test]
async fn artifacts_and_run_cards_round_trip() {
    let run = Uuid::from_u128(1);
    let mut warehouse = Warehouse::new();
    warehouse.revise(run, 0, &revision(0, None));
    warehouse.link_cards(run, 1, &["model-a", "data-b"]);
    warehouse.record_artifacts(
        run,
        2,
        &[
            ArtifactRow {
                path: "plots/roc.png".to_owned(),
                target: ArtifactTarget::File {
                    storage_path: "tenants/t/cards/c1/files/roc.png".to_owned(),
                },
                recorded_at: at(2),
            },
            ArtifactRow {
                path: "predictions".to_owned(),
                target: ArtifactTarget::Table {
                    table_uid: "tbl-1".to_owned(),
                    table_name: "bifrost.datasets.predictions".to_owned(),
                },
                recorded_at: at(2),
            },
        ],
    );

    let card_batches = warehouse
        .answer(&HistoryReader::run_cards_sql(&[(run, at(0))]))
        .await;
    let mut uids = Vec::new();
    for batch in &card_batches {
        for row in 0..batch.num_rows() {
            uids.push(required(batch, "card_uid", row).expect("card_uid"));
        }
    }
    uids.sort();
    assert_eq!(uids, ["data-b", "model-a"]);

    // Pairing `(run_id, run_started_at)` prevents a superseded attempt of one
    // Run whose `run_started_at` happens to equal another requested Run's start
    // from leaking stale `run_cards` rows, and an empty input yields valid SQL.
    let other_run = Uuid::from_u128(2);
    let stale_op = Operation {
        run_id: run,
        experiment_uid: EXPERIMENT,
        started_at: at(10),
        sequence: 3,
    };
    let stale_row = RunCardRow {
        card_uid: "stale-attempt-card".to_owned(),
        card_kind: "Model".to_owned(),
        card_name: "stale-attempt-card".to_owned(),
        card_version: "1.0.0".to_owned(),
        recorded_at: at(10),
    };
    warehouse.hold(
        RunCardsTable::NAME,
        3,
        stale_op.run_cards(&[stale_row]).expect("stale row builds"),
    );
    let other_op = Operation {
        run_id: other_run,
        experiment_uid: EXPERIMENT,
        started_at: at(10),
        sequence: 4,
    };
    let other_row = RunCardRow {
        card_uid: "other-run-card".to_owned(),
        card_kind: "Model".to_owned(),
        card_name: "other-run-card".to_owned(),
        card_version: "1.0.0".to_owned(),
        recorded_at: at(10),
    };
    warehouse.hold(
        RunCardsTable::NAME,
        4,
        other_op.run_cards(&[other_row]).expect("other row builds"),
    );

    let paired_batches = warehouse
        .answer(&HistoryReader::run_cards_sql(&[
            (run, at(0)),
            (other_run, at(10)),
        ]))
        .await;
    let mut paired_uids = Vec::new();
    for batch in &paired_batches {
        for row in 0..batch.num_rows() {
            paired_uids.push(required(batch, "card_uid", row).expect("card_uid"));
        }
    }
    paired_uids.sort();
    assert_eq!(paired_uids, ["data-b", "model-a", "other-run-card"]);

    let empty_batches = warehouse.answer(&HistoryReader::run_cards_sql(&[])).await;
    let empty_rows: usize = empty_batches.iter().map(RecordBatch::num_rows).sum();
    assert_eq!(empty_rows, 0);

    let artifact_batches = warehouse
        .answer(&HistoryReader::artifacts_sql(run, at(0)))
        .await;
    let mut rows = Vec::new();
    for batch in &artifact_batches {
        for row in 0..batch.num_rows() {
            rows.push((
                required(batch, "path", row).expect("path"),
                required(batch, "kind", row).expect("kind"),
                text(batch, "storage_path", row).expect("storage_path"),
                text(batch, "table_uid", row).expect("table_uid"),
                int(batch, RECORD_ORDINAL, row).expect("ordinal"),
            ));
        }
    }
    rows.sort_by_key(|row| row.4);
    assert_eq!(
        rows,
        [
            (
                "plots/roc.png".to_owned(),
                "file".to_owned(),
                Some("tenants/t/cards/c1/files/roc.png".to_owned()),
                None,
                0,
            ),
            (
                "predictions".to_owned(),
                "table".to_owned(),
                None,
                Some("tbl-1".to_owned()),
                1,
            ),
        ]
    );
}

/// A parameter filter selects the Runs that fixed that name with the
/// same type and value, and every filter must hold. A Run that fixed the
/// name with another type, even text that is no number, is no match and
/// never fails the search.
///
/// # Panics
/// Panics when a filter selects another Run or the search fails.
#[tokio::test]
async fn a_parameter_filter_matches_type_and_value_across_mixed_types() {
    let values = [
        ParameterValue::Int(6),
        ParameterValue::Float(6.0),
        ParameterValue::Str("six".to_owned()),
        ParameterValue::Str("6".to_owned()),
        ParameterValue::Bool(true),
        ParameterValue::Json(serde_json::json!({"layers": [6, 3.0], "bias": true})),
    ];
    let mut warehouse = Warehouse::new();
    for (position, value) in (1_u128..).zip(&values) {
        let run = Uuid::from_u128(position);
        let second = i64::try_from(position).expect("a small position");
        warehouse.revise(run, 0, &revision(second, None));
        warehouse.fix(
            run,
            1,
            &[("depth", value.clone()), ("seed", ParameterValue::Int(1))],
        );
    }

    for (position, value) in (1_u128..).zip(&values) {
        let filter = BTreeMap::from([
            ("depth".to_owned(), value.clone()),
            ("seed".to_owned(), ParameterValue::Int(1)),
        ]);
        assert_eq!(
            warehouse.fixing(&filter).await,
            [Uuid::from_u128(position)],
            "{value:?}"
        );
    }
    let other = BTreeMap::from([
        ("depth".to_owned(), ParameterValue::Int(6)),
        ("seed".to_owned(), ParameterValue::Int(2)),
    ]);
    assert!(warehouse.fixing(&other).await.is_empty());
}

/// The latest observation of a Run's series of one name is its highest
/// step, then its newest observation, then its last recorded position;
/// another Run's rows are not read.
///
/// # Panics
/// Panics when a series' latest value is another observation's.
#[tokio::test]
async fn latest_is_the_highest_step_then_newest_per_series() {
    let (run, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let mut warehouse = Warehouse::new();
    warehouse.observe(
        run,
        1,
        &[
            ("auc", 0.5, 1, 10),
            ("auc", 0.7, 2, 11),
            ("loss", 0.3, 5, 12),
        ],
    );
    // A later operation logs a higher step, an older step again, and
    // the same step twice at one instant.
    warehouse.observe(
        run,
        2,
        &[
            ("auc", 0.9, 2, 20),
            ("auc", 0.6, 1, 21),
            ("loss", 0.2, 5, 12),
            ("loss", 0.1, 5, 12),
        ],
    );
    warehouse.observe(run, 3, &[("auc", 0.8, 2, 15)]);
    warehouse.observe(other, 9, &[("auc", 1.0, 99, 99)]);

    let mut latest: Vec<(String, f64, i64, DateTime<Utc>, i64, i64)> = warehouse
        .observations(&HistoryReader::latest_sql(
            Scope::Runs(&[run]),
            Interval::default(),
        ))
        .await
        .into_iter()
        .map(|metric| {
            (
                metric.name,
                metric.value,
                metric.step,
                metric.observed_at,
                metric.sequence,
                metric.ordinal,
            )
        })
        .collect();
    latest.sort_by(|left, right| left.0.cmp(&right.0));

    // Every field of a latest observation is that one observation's.
    assert_eq!(
        latest,
        [
            ("auc".to_owned(), 0.9, 2, at(20), 2, 0),
            ("loss".to_owned(), 0.1, 5, at(12), 2, 3),
        ]
    );
}

/// A metric's history is every sample in recording order, repeated
/// samples included, continued after a recorded position, and bounded by
/// the page size.
///
/// # Panics
/// Panics when a page holds other samples or another order.
#[tokio::test]
async fn history_pages_in_recording_order() {
    let run = Uuid::from_u128(1);
    let mut warehouse = Warehouse::new();
    warehouse.observe(run, 2, &[("auc", 0.9, 2, 20), ("auc", 0.9, 2, 20)]);
    warehouse.observe(
        run,
        1,
        &[
            ("auc", 0.5, 1, 10),
            ("loss", 0.3, 1, 10),
            ("auc", 0.7, 1, 10),
        ],
    );
    let recorded = HistoryOrder {
        keys: MetricHistoryOrder::Recorded,
        direction: SortDirection::Asc,
    };
    let page = async |after: Option<&[i64]>, limit| -> Vec<(i64, i64, f64)> {
        let sql = HistoryReader::metric_history_sql(
            run,
            "auc",
            Interval::default(),
            recorded,
            after,
            limit,
        );
        warehouse
            .observations(&sql)
            .await
            .into_iter()
            .map(|metric| (metric.sequence, metric.ordinal, metric.value))
            .collect()
    };

    assert_eq!(
        page(None, 10).await,
        [(1, 0, 0.5), (1, 2, 0.7), (2, 0, 0.9), (2, 1, 0.9)]
    );
    assert_eq!(page(None, 2).await, [(1, 0, 0.5), (1, 2, 0.7)]);
    assert_eq!(page(Some(&[1, 2]), 10).await, [(2, 0, 0.9), (2, 1, 0.9)]);
}

/// A history page in another order continues strictly after its last
/// observation's keys in that order and direction: by step descending,
/// equal steps at one instant resolve by the later accepted position
/// first; by observation time ascending, bounds are half-open.
///
/// # Panics
/// Panics when a page skips, repeats or misorders an observation.
#[tokio::test]
async fn history_pages_continue_in_any_order_within_bounds() {
    let run = Uuid::from_u128(1);
    let mut warehouse = Warehouse::new();
    warehouse.observe(
        run,
        1,
        &[("auc", 0.5, 1, 0), ("auc", 0.9, 2, 60), ("auc", 0.8, 2, 60)],
    );
    let pages = async |order: HistoryOrder, observed: Interval| -> Vec<f64> {
        let mut values = Vec::new();
        let mut after: Option<[i64; 4]> = None;
        loop {
            let sql = HistoryReader::metric_history_sql(
                run,
                "auc",
                observed,
                order,
                after.as_ref().map(|keys| &keys[..]),
                1,
            );
            let page = warehouse.observations(&sql).await;
            let Some(last) = page.last() else {
                break values;
            };
            after = Some(order.key(last));
            values.extend(page.iter().map(|metric| metric.value));
        }
    };
    let order = |keys, direction| HistoryOrder { keys, direction };

    assert_eq!(
        pages(
            order(MetricHistoryOrder::Step, SortDirection::Desc),
            Interval::default()
        )
        .await,
        [0.8, 0.9, 0.5]
    );
    assert_eq!(
        pages(
            order(MetricHistoryOrder::Recorded, SortDirection::Asc),
            Interval::default()
        )
        .await,
        [0.5, 0.9, 0.8]
    );
    let late = Interval {
        from: Some(at(60)),
        before: None,
    };
    assert_eq!(
        pages(
            order(MetricHistoryOrder::ObservedAt, SortDirection::Asc),
            late
        )
        .await,
        [0.9, 0.8]
    );
    let early = Interval {
        from: None,
        before: Some(at(60)),
    };
    assert_eq!(
        pages(
            order(MetricHistoryOrder::ObservedAt, SortDirection::Asc),
            early
        )
        .await,
        [0.5]
    );
}

/// A search reads only what it asks about: without a metric predicate
/// or metric order it scans no metric, a metric search aggregates only
/// the series it names, of the Runs it selects and the start cohort it
/// bounds, to their latest value by an ordered aggregation rather than a
/// ranking window, and no search projects the revision columns only a
/// Run read decodes. A Run read's latest values are the same ordered
/// aggregation.
///
/// # Panics
/// Panics when the optimized plan of a search reads a table or column
/// it does not need.
#[tokio::test]
async fn a_search_scans_only_the_tables_and_series_it_reads() {
    let warehouse = Warehouse::new();
    let labels = Labels::default();
    let parameters = BTreeMap::new();
    let selection = |metrics: Vec<SeriesPredicate<'static>>, order_by| Selection {
        experiment_uid: Some(EXPERIMENT),
        statuses: &[],
        parent: None,
        run_ids: &[],
        started: Interval {
            from: Some(at(0)),
            before: None,
        },
        ended: Interval::default(),
        observed: Interval::default(),
        labels: &labels,
        source: None,
        parameters: &parameters,
        cards: Vec::new(),
        metrics,
        order_by,
        direction: SortDirection::Asc,
        after: None,
        limit: 10,
    };
    let plan = async |selection: &Selection<'_>| {
        let (sql, binds) = HistoryReader::select_sql(selection);
        warehouse
            .answer(&(format!("EXPLAIN {sql}"), binds))
            .await
            .iter()
            .map(|batch| {
                arrow::util::pretty::pretty_format_batches(std::slice::from_ref(batch))
                    .expect("a plan prints")
                    .to_string()
            })
            .collect::<String>()
    };

    let by_start = plan(&selection(Vec::new(), OrderBy::Started)).await;
    assert!(!by_start.contains("experiments.metrics"), "{by_start}");
    for column in ["hardware_limitations", "description"] {
        assert!(!by_start.contains(column), "{column}: {by_start}");
    }

    let auc = vec![SeriesPredicate {
        name: "auc",
        op: Comparison::Gt,
        value: 0.5,
    }];
    let by_loss = plan(&selection(auc, OrderBy::Metric("loss"))).await;
    assert!(by_loss.contains("experiments.metrics"), "{by_loss}");
    assert!(
        by_loss.contains(r#"name IN ([Utf8("auc"), Utf8("loss")])"#)
            || by_loss.contains(r#"name = Utf8("auc") OR"#)
            || (by_loss.contains(r#"name = Utf8("auc")"#)
                && by_loss.contains(r#"name = Utf8("loss")"#)),
        "{by_loss}"
    );
    // The revision ranking is the only window; the series are aggregated.
    assert_eq!(
        by_loss.matches("row_number").count(),
        by_start.matches("row_number").count(),
        "{by_loss}"
    );
    assert!(
        by_loss.contains("first_value(observation.value) ORDER BY [observation.step DESC"),
        "{by_loss}"
    );
    // The metric scan is the filter naming the series; it carries the
    // start cohort.
    let series_scan = |plan: &str, needle: &str| {
        plan.lines().any(|line| {
            line.contains("FilterExec") && line.contains("name@") && line.contains(needle)
        })
    };
    assert!(series_scan(&by_loss, "run_started_at@"), "{by_loss}");

    let runs = [Uuid::from_u128(1), Uuid::from_u128(2)];
    let chosen = Selection {
        run_ids: &runs,
        ..selection(
            vec![SeriesPredicate {
                name: "auc",
                op: Comparison::Gt,
                value: 0.5,
            }],
            OrderBy::Started,
        )
    };
    let by_chosen = plan(&chosen).await;
    assert!(series_scan(&by_chosen, &runs[0].to_string()), "{by_chosen}");

    let (sql, binds) = HistoryReader::latest_sql(Scope::Runs(&runs), Interval::default());
    let hydrated = warehouse
        .answer(&(format!("EXPLAIN {sql}"), binds))
        .await
        .iter()
        .map(|batch| {
            arrow::util::pretty::pretty_format_batches(std::slice::from_ref(batch))
                .expect("a plan prints")
                .to_string()
        })
        .collect::<String>();
    assert!(!hydrated.contains("row_number"), "{hydrated}");
    assert!(hydrated.contains("first_value(named_struct("), "{hydrated}");
}

/// Every read the history serves filters, bounds and projects at its
/// source: the exact Experiment or the supplied Runs narrow the revision
/// scan, current-state predicates wait for the latest revision, child
/// filters are semijoins, and each hydration and history page reads only
/// its Runs.
#[tokio::test]
async fn every_read_shape_filters_and_projects_at_its_source() {
    let warehouse = Warehouse::new();
    let labels: Labels = [(
        "team".parse().expect("a key"),
        "core".parse().expect("a value"),
    )]
    .into_iter()
    .collect();
    let mut parameters = BTreeMap::new();
    parameters.insert("max_depth".to_owned(), ParameterValue::Int(8));
    let runs = [Uuid::from_u128(1), Uuid::from_u128(2)];
    let statuses = [RunStatus::Finished];
    let exact = Selection {
        experiment_uid: Some(EXPERIMENT),
        statuses: &statuses,
        parent: None,
        run_ids: &[],
        started: Interval {
            from: Some(at(0)),
            before: Some(at(100)),
        },
        ended: Interval {
            from: Some(at(0)),
            before: None,
        },
        observed: Interval {
            from: Some(at(0)),
            before: Some(at(50)),
        },
        labels: &labels,
        source: None,
        parameters: &parameters,
        cards: vec!["card"],
        metrics: vec![SeriesPredicate {
            name: "auc",
            op: Comparison::Gt,
            value: 0.5,
        }],
        order_by: OrderBy::Metric("loss"),
        direction: SortDirection::Asc,
        after: None,
        limit: 11,
    };
    let discovery = Selection {
        experiment_uid: None,
        run_ids: &runs,
        ..exact.clone()
    };
    let explain = async |(sql, binds): (String, Binds)| {
        let printed = warehouse
            .answer(&(format!("EXPLAIN {sql}"), binds))
            .await
            .iter()
            .map(|batch| {
                arrow::util::pretty::pretty_format_batches(std::slice::from_ref(batch))
                    .expect("a plan prints")
                    .to_string()
            })
            .collect::<String>();
        printed
            .split_once("physical_plan")
            .expect("a physical plan")
            .1
            .to_owned()
    };
    let has = |plan: &str, needles: &[&str]| {
        plan.lines()
            .any(|line| needles.iter().all(|needle| line.contains(needle)))
    };
    let count = |plan: &str, needles: &[&str]| {
        plan.lines()
            .filter(|line| needles.iter().all(|needle| line.contains(needle)))
            .count()
    };

    let selected = explain(HistoryReader::select_sql(&exact)).await;
    let across = explain(HistoryReader::select_sql(&discovery)).await;
    for plan in [&selected, &across] {
        assert!(
            has(
                plan,
                &[
                    "FilterExec",
                    "row_number()",
                    "= 1",
                    "status@",
                    "= finished",
                    "started_at@",
                    "ended_at@",
                    "= core"
                ]
            ),
            "{plan}"
        );
        assert_eq!(count(plan, &["FilterExec", "= finished"]), 1, "{plan}");
        assert_eq!(
            count(plan, &["join_type=LeftSemi, on=[(run_id@0, run_id@0)]"]),
            3,
            "{plan}"
        );
        assert!(
            has(plan, &["TopK(fetch=11)", "sort_value@", "run_id@"]),
            "{plan}"
        );
        // Parameter name filters at the scan; first-recorded-value selection
        // precedes matching value_type/value_int so later ignored rows cannot match.
        assert!(has(plan, &["FilterExec", "= max_depth"]), "{plan}");
        assert!(
            has(
                plan,
                &["FilterExec", "value_type@", "= int", "value_int@", "= 8"]
            ),
            "{plan}"
        );
        assert!(has(plan, &["FilterExec", "card_uid@", "= card"]), "{plan}");
        assert!(
            has(
                plan,
                &[
                    "FilterExec: first_value(observation.value) ORDER BY",
                    "> 0.5"
                ]
            ),
            "{plan}"
        );
        assert_eq!(
            count(plan, &["FilterExec", "observed_at@", ">= 1800000000000000"]),
            2,
            "{plan}"
        );
    }
    assert!(
        has(
            &selected,
            &[
                "FilterExec: experiment_card_uid@0 = experiment-uid",
                "run_sequence@"
            ]
        ),
        "{selected}"
    );
    assert!(!across.contains("experiment-uid"), "{across}");
    assert!(
        has(
            &across,
            &[
                "FilterExec: run_id@",
                &runs[0].to_string(),
                &runs[1].to_string()
            ]
        ),
        "{across}"
    );

    let recorded = explain(HistoryReader::recorded_sql(&runs)).await;
    assert!(!recorded.contains("observed_at"), "{recorded}");
    assert!(
        has(
            &recorded,
            &[
                "FilterExec: run_id@",
                &runs[0].to_string(),
                &runs[1].to_string()
            ]
        ),
        "{recorded}"
    );
    let latest = explain(HistoryReader::latest_sql(
        Scope::Runs(&runs),
        Interval {
            from: Some(at(0)),
            before: Some(at(9)),
        },
    ))
    .await;
    assert!(!latest.contains("row_number"), "{latest}");
    assert!(
        has(
            &latest,
            &[
                "FilterExec",
                &runs[0].to_string(),
                "observed_at@",
                ">= 1800000000000000",
                "< 1800000009000000"
            ]
        ),
        "{latest}"
    );
    let fixed = explain(HistoryReader::parameters_sql(Scope::Runs(&runs))).await;
    assert!(has(&fixed, &["FilterExec: run_id@"]), "{fixed}");
    assert!(
        has(&fixed, &["FilterExec: row_number()", "value_json@"]),
        "{fixed}"
    );
    let hardware = explain(HistoryReader::hardware_sql(&runs)).await;
    assert!(
        has(
            &hardware,
            &[
                "FilterExec: run_id@",
                &runs[0].to_string(),
                &runs[1].to_string()
            ]
        ),
        "{hardware}"
    );
    assert!(
        has(&hardware, &["AggregateExec", "name@", "run_id@", "aggr=[]"]),
        "{hardware}"
    );
    let cards = explain(HistoryReader::run_cards_sql(&[
        (runs[0], at(0)),
        (runs[1], at(1)),
    ]))
    .await;
    assert!(
        has(
            &cards,
            &[
                "FilterExec",
                &runs[0].to_string(),
                &runs[1].to_string(),
                "run_started_at@",
                "card_uid@"
            ]
        ),
        "{cards}"
    );
    let artifacts = explain(HistoryReader::artifacts_sql(runs[0], at(0))).await;
    assert!(
        has(
            &artifacts,
            &["FilterExec: run_id@", "run_started_at@", "storage_path@"]
        ),
        "{artifacts}"
    );

    let page = explain(HistoryReader::metric_history_sql(
        runs[0],
        "auc",
        Interval {
            from: Some(at(0)),
            before: None,
        },
        HistoryOrder {
            keys: MetricHistoryOrder::default(),
            direction: SortDirection::Asc,
        },
        Some(&[1, 2, 3, 4]),
        3,
    ))
    .await;
    assert!(
        has(
            &page,
            &[
                "FilterExec: run_id@",
                "name@",
                "= auc",
                "observed_at@",
                "run_sequence@0 > 1 OR"
            ]
        ),
        "{page}"
    );
    assert!(
        has(
            &page,
            &[
                "TopK(fetch=3)",
                "run_sequence@0 ASC",
                "record_ordinal@1 ASC"
            ]
        ),
        "{page}"
    );
}

/// Every pick of a batch of metric histories is one bounded window over
/// a scan already narrowed to its Runs, names and positions, a table page
/// picks each path's latest output before looking at its kind, and a
/// hardware page stops at its size after filtering its exact Experiment,
/// Run and position at the source.
#[tokio::test]
async fn comparison_and_output_pages_filter_and_stop_at_their_source() {
    let warehouse = Warehouse::new();
    let runs = [Uuid::from_u128(1), Uuid::from_u128(2)];
    let recorded = RecordedRun {
        run_id: runs[0],
        experiment_uid: EXPERIMENT.to_owned(),
        revision: revision(0, None),
    };
    let explain = async |(sql, binds): (String, Binds)| {
        warehouse
            .answer(&(format!("EXPLAIN {sql}"), binds))
            .await
            .iter()
            .map(|batch| {
                arrow::util::pretty::pretty_format_batches(std::slice::from_ref(batch))
                    .expect("a plan prints")
                    .to_string()
            })
            .collect::<String>()
            .split_once("physical_plan")
            .expect("a physical plan")
            .1
            .to_owned()
    };
    let has = |plan: &str, needles: &[&str]| {
        plan.lines()
            .any(|line| needles.iter().all(|needle| line.contains(needle)))
    };
    let (first, second) = (runs[0].to_string(), runs[1].to_string());

    let hardware = explain(HistoryReader::hardware_samples_sql(
        &recorded,
        Some([1_800_000_060_000_000, 2, 1]),
        2,
    ))
    .await;
    assert!(
        has(
            &hardware,
            &[
                "FilterExec",
                "= experiment-uid",
                &first,
                "observed_at@",
                "> 1800000060000000",
                "run_sequence@",
                "record_ordinal@",
            ]
        ),
        "{hardware}"
    );
    assert!(
        has(
            &hardware,
            &["TopK(fetch=2)", "observed_at@", "record_ordinal@"]
        ),
        "{hardware}"
    );

    let tables = explain(HistoryReader::tables_sql(
        &recorded,
        TablePaths::After(Some("m")),
        2,
    ))
    .await;
    assert!(
        has(
            &tables,
            &["FilterExec", &first, "run_started_at@", "path@", "> m"]
        ),
        "{tables}"
    );
    assert!(
        has(
            &tables,
            &[
                "FilterExec",
                "row_number()",
                "= 1",
                "kind@",
                "= table",
                "fetch=2",
            ]
        ),
        "{tables}"
    );

    let histories = explain(HistoryReader::metric_histories_sql(
        &[
            SeriesPage {
                run: runs[0],
                name: "auc",
                after: Some([1, 2, 3, 4]),
            },
            SeriesPage {
                run: runs[1],
                name: "loss",
                after: None,
            },
        ],
        HistoryOrder {
            keys: MetricHistoryOrder::Step,
            direction: SortDirection::Asc,
        },
        3,
    ))
    .await;
    assert!(
        has(
            &histories,
            &["FilterExec", &second, "= auc", "= loss", "step@", "> 1"]
        ),
        "{histories}"
    );
    assert!(
        has(&histories, &["ProjectionExec", "run_id@", &first]),
        "{histories}"
    );
    assert_eq!(
        histories.matches("DataSourceExec").count(),
        1,
        "{histories}"
    );
    assert!(
        has(&histories, &["FilterExec", "row_number()", "<= 3"]),
        "{histories}"
    );
}

/// A path's current output is its last recorded one: a file recorded over
/// a table hides it, a table recorded over a file is listed, and a table
/// recorded twice, even within one operation, is its later reference.
#[tokio::test]
async fn a_table_page_lists_only_paths_that_still_hold_a_table() {
    let mut warehouse = Warehouse::new();
    let run = Uuid::from_u128(1);
    let output = |path: &str, table: Option<&str>| ArtifactRow {
        path: path.to_owned(),
        target: table.map_or_else(
            || ArtifactTarget::File {
                storage_path: format!("stored/{path}"),
            },
            |table| ArtifactTarget::Table {
                table_uid: table.to_owned(),
                table_name: table.to_owned(),
            },
        ),
        recorded_at: at(1),
    };
    warehouse.revise(run, 1, &revision(0, None));
    warehouse.record_artifacts(
        run,
        1,
        &[
            output("replaced", Some("old")),
            output("became", None),
            output("twice", Some("first")),
            output("twice", Some("second")),
        ],
    );
    warehouse.record_artifacts(
        run,
        2,
        &[output("replaced", None), output("became", Some("new"))],
    );
    let recorded = warehouse.recorded(run).await.expect("the Run");
    let listed = async |paths: TablePaths<'_>| {
        let mut listed = Vec::new();
        for batch in &warehouse
            .answer(&HistoryReader::tables_sql(&recorded, paths, 10))
            .await
        {
            for row in 0..batch.num_rows() {
                listed.push((
                    required(batch, "path", row).expect("a path"),
                    required(batch, "table_uid", row).expect("a table UID"),
                ));
            }
        }
        listed
    };
    let pair = |path: &str, table: &str| (path.to_owned(), table.to_owned());
    assert_eq!(
        listed(TablePaths::After(None)).await,
        [pair("became", "new"), pair("twice", "second")]
    );
    assert_eq!(
        listed(TablePaths::After(Some("became"))).await,
        [pair("twice", "second")]
    );
    assert_eq!(listed(TablePaths::At("replaced")).await, []);
    assert_eq!(
        listed(TablePaths::At("twice")).await,
        [pair("twice", "second")]
    );
}
