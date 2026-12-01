//! The Bifrost L1 workload of one [`Experiment`]: one server and one closed
//! loop per measured step.
//!
//! `writes-parquet` loads no fixture: every write window
//! takes its rows from a cursor that only grows, so each repetition writes
//! fresh identities instead of retrying earlier ones. `hot` teaches the
//! server its span layout, then loads its two [`Half`]s and stages the
//! first through the benchmark control; `parquet` also
//! loads each write path's storage sample, settles everything once, and
//! reads the settled-state facts before any window. `production` loads
//! the events and spans and, through its [`Ui`] on its own tenant, the UI
//! journey once under production settings, then asks each step's one cold
//! request and records the layout around every step, never moving a row.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use wyrd_testing::release_server::PEAK_SAMPLE_INTERVAL_MS;

use async_trait::async_trait;
use num_traits::ToPrimitive;
use wyrd_testing::capacity::{Expected, NANOS_PER_MS, Population, Window};
use wyrd_testing::experiment::{ExperimentError, Phase, Reading, Repetition, Role, Step, Workload};
use wyrd_testing::release_server::{LocalServer, Metrics};

use crate::query::run::{
    Admission, Bench, OTLP_DRIVER_ROOT, OTLP_EXPORT_ROOT, Outcome, Sender, WRONG_RESULT, ask,
};
use crate::query::telemetry::{self, Telemetry};
use crate::query::ui::{self, workload::Ui};
use crate::query::workload::{Case, Fixture, Rows, TABLE};
use crate::query::{
    Experiment, Half, Lane, OTLP_DECODE_PHASE, PAIR, PHASE_STATISTICS, PRODUCTION_UI,
    PRODUCTION_UI_TENANT, Read, Residence, SETTLED, SPLIT, Scale, WRITE_EVENT_ROWS_PER_DAY,
    WRITE_FIXTURE_ROWS, WRITE_PHASES, WriteOp, client, clients, lanes, learn_span_layout,
    parquet_bytes, platform, read_op, start, table_files,
};

/// Concurrent writers loading the read fixture.
const LOADERS: usize = 16;

/// How long the read fixture may take to publish after its load.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Scribe's counter of Arrow bytes inserted into memtables.
pub const INSERTED: &str = "bifrost_scribe_memtable_bytes_inserted_total";

/// The outcome every judged Bifrost server timing has.
pub const SUCCESS: &str = "success";

/// The statement and exact answer a read asks for each sequence number.
type Question = Arc<dyn Fn(u64) -> (String, Rows) + Send + Sync>;

/// The L1 server, its fixture, and the shared cursors of every closed loop.
pub struct Isolated {
    /// Where the server log is kept.
    logs: PathBuf,
    /// The experiment this workload runs.
    experiment: Experiment,
    /// The fixture sizes it loads.
    scale: Scale,
    /// The write paths a write experiment opens lanes and provisions
    /// tenants and tables for: those its selected steps run.
    writes: Vec<WriteOp>,
    /// Tenants [`WriteOp::TenantLogs`] spreads its records over.
    tenants: usize,
    /// The running server, once prepared; `production`'s [`Ui`] shares it.
    server: Option<Arc<LocalServer>>,
    /// `production`'s UI journey and page step, once loaded.
    ui: Option<Ui>,
    /// The current `production` step's cold request and layout before it,
    /// read before its warmup and set on each of its windows.
    opening: Option<(String, Repetition)>,
    /// The query handle and exact answers, once prepared.
    bench: Option<Arc<Bench>>,
    /// Each loaded `hot` half's events questions and exact answers.
    halves: Vec<(Half, Arc<Bench>)>,
    /// Each write path's sender, in [`WriteOp::ALL`] order, once prepared.
    senders: Vec<Lane>,
    /// The statement sequence every read window continues.
    sequence: Arc<AtomicU64>,
    /// Spans the span table holds once prepared: indices `0..spans` of the
    /// spans lane's generator.
    spans: i64,
    /// Each span filter's statement and exact answer, once prepared.
    filters: Vec<(Read, (String, Rows))>,
    /// The `parquet` settled-state facts, by step and metric, read once in
    /// [`Workload::prepare`].
    settled: Vec<(&'static str, &'static str, Reading)>,
}

impl Isolated {
    /// An unprepared `experiment` at `scale` keeping its server log under
    /// `logs`, writing through `writes` when it is a write experiment, with
    /// [`WriteOp::TenantLogs`] spread over `tenants`.
    pub fn new(
        logs: PathBuf,
        experiment: Experiment,
        scale: Scale,
        writes: Vec<WriteOp>,
        tenants: usize,
    ) -> Self {
        Self {
            logs,
            experiment,
            scale,
            writes,
            tenants,
            server: None,
            ui: None,
            opening: None,
            bench: None,
            halves: Vec::new(),
            senders: Vec::new(),
            sequence: Arc::new(AtomicU64::new(0)),
            spans: 0,
            filters: Vec::new(),
            settled: Vec::new(),
        }
    }

    /// Loads spans `first..last` of the spans lane's generator.
    ///
    /// # Errors
    ///
    /// Returns a workload error when the spans lane did not open or the load
    /// ran short or with errors.
    async fn load_spans(&self, first: i64, last: i64) -> Result<(), ExperimentError> {
        let (_, sender, cursor) = self
            .senders
            .iter()
            .find(|(op, ..)| *op == WriteOp::Spans)
            .ok_or_else(|| ExperimentError::workload("the spans lane did not open"))?;
        cursor.store(first, Ordering::Relaxed);
        let loaded = sender
            .closed_loop(cursor, last, LOADERS, Admission::default())
            .await;
        if loaded.error_count() > 0 || loaded.rows != (last - first).cast_unsigned() {
            return Err(ExperimentError::workload(format!(
                "spans {first}..{last} loaded {} spans with errors {:?}",
                loaded.rows, loaded.errors
            )));
        }
        Ok(())
    }

    /// Prepares `hot`: publishes a day-2 span sample through the production
    /// claim path and requires it to have taught the server a
    /// `bifrost.traces` Variant layout, then loads each [`Half`], events
    /// then spans, staging the staged half before the memtable half loads.
    ///
    /// Nothing else moves rows under the `hot` settings, so placement needs
    /// no check beyond the publish and stage counts.
    ///
    /// # Errors
    ///
    /// Returns a workload error for an unprepared workload, a failed
    /// platform sign-in, a load that ran short or with errors, a failed or
    /// empty publish, no learned layout, or a stage that moved fewer rows
    /// than the half holds.
    async fn prepare_hot(&mut self) -> Result<(), ExperimentError> {
        let Some(server) = &self.server else {
            return Err(ExperimentError::workload("the workload was not prepared"));
        };
        let client = client(server).map_err(ExperimentError::workload)?;
        let platform = platform(server).await.map_err(ExperimentError::workload)?;
        let events = self.scale.standard;
        self.load_spans(
            WRITE_FIXTURE_ROWS,
            WRITE_FIXTURE_ROWS + self.scale.spans / 2,
        )
        .await?;
        learn_span_layout(server)
            .await
            .map_err(ExperimentError::workload)?;
        let whole = Fixture {
            first: 0,
            rows: events,
        };
        let loader = Sender::native(&client, &[TABLE], whole)
            .await
            .map_err(ExperimentError::workload)?;
        let generator = Telemetry {
            spans: WRITE_FIXTURE_ROWS,
            wide: false,
        };
        for half in Half::ALL {
            let (first, last) = half.range(events);
            let loaded = loader
                .closed_loop(
                    &Arc::new(AtomicI64::new(first)),
                    last,
                    LOADERS,
                    Admission::default(),
                )
                .await;
            if loaded.error_count() > 0 || loaded.rows != (last - first).cast_unsigned() {
                return Err(ExperimentError::workload(format!(
                    "the {half:?} events loaded {} of {} rows with errors {:?}",
                    loaded.rows,
                    last - first,
                    loaded.errors
                )));
            }
            let cases: Vec<Case> = self
                .experiment
                .reads()
                .iter()
                .filter_map(|(_, read, _)| match read {
                    Read::HalfEvents(case, of) if *of == half => Some(*case),
                    _ => None,
                })
                .collect();
            let fixture = Fixture {
                first,
                rows: last - first,
            };
            self.halves
                .push((half, Arc::new(Bench::new(&client, fixture, &cases))));
            let (spans_first, spans_last) = half.range(self.scale.spans);
            self.load_spans(spans_first, spans_last).await?;
            self.filters.extend([
                (
                    Read::HalfShredded(half),
                    generator.bounded_filter(true, spans_first, spans_last),
                ),
                (
                    Read::HalfLongTail(half),
                    generator.bounded_filter(false, spans_first, spans_last),
                ),
            ]);
            if half == Half::Staged {
                let rows = (last - first) + (spans_last - spans_first);
                let staged = platform
                    .stage_scribe()
                    .await
                    .map_err(ExperimentError::workload)?;
                if staged < rows.cast_unsigned() {
                    return Err(ExperimentError::workload(format!(
                        "staging the {half:?} half moved {staged} of its {rows} rows"
                    )));
                }
            }
        }
        self.bench = Some(Arc::new(Bench::new(&client, whole, &[])));
        Ok(())
    }

    /// The bench that asks `read` and the statement and exact answer it
    /// asks for each sequence number: the events questions of the whole
    /// fixture or of one `hot` half, a span trace lookup, or a span filter.
    ///
    /// # Errors
    ///
    /// Returns a workload error when the fixture `read` needs was not
    /// loaded.
    fn questions(&self, read: Read) -> Result<(Arc<Bench>, Question), ExperimentError> {
        let bench = self
            .bench
            .as_ref()
            .ok_or_else(|| ExperimentError::workload("the read fixture was not loaded"))?;
        Ok(match read {
            Read::Events(case) => {
                let asker = Arc::clone(bench);
                (
                    Arc::clone(bench),
                    Arc::new(move |sequence| asker.question(case, sequence)),
                )
            }
            Read::HalfEvents(case, half) => {
                let (_, half_bench) = self
                    .halves
                    .iter()
                    .find(|(loaded, _)| *loaded == half)
                    .ok_or_else(|| {
                        ExperimentError::workload(format!("the {half:?} half was not loaded"))
                    })?;
                let asker = Arc::clone(half_bench);
                (
                    Arc::clone(half_bench),
                    Arc::new(move |sequence| asker.question(case, sequence)),
                )
            }
            Read::Trace => {
                let spans = self.spans;
                (
                    Arc::clone(bench),
                    Arc::new(move |sequence| Telemetry::trace_lookup(spans, sequence)),
                )
            }
            Read::Shredded | Read::LongTail | Read::HalfShredded(_) | Read::HalfLongTail(_) => {
                let (_, question) = self
                    .filters
                    .iter()
                    .find(|(filter, _)| *filter == read)
                    .cloned()
                    .ok_or_else(|| ExperimentError::workload("the span fixture was not loaded"))?;
                (Arc::clone(bench), Arc::new(move |_| question.clone()))
            }
        })
    }

    /// Prepares `production` on its started server: loads
    /// [`Scale::production_spans`] spans and the [`Scale::production`]
    /// events fixture into the first tenant through the production ingest
    /// paths, each load checked exact, then the default UI journey into
    /// [`PRODUCTION_UI_TENANT`] ([`Ui::load`]), then flushes everything
    /// once through Scribe's production flush path (`publish_scribe`), so
    /// every query reads the same fully published layout.
    ///
    /// # Errors
    ///
    /// Returns a workload error for an unprepared workload, a load that ran
    /// short or with errors, a [`Ui::load`] failure, or a failed flush.
    async fn prepare_production(&mut self) -> Result<(), ExperimentError> {
        let server = Arc::clone(
            self.server
                .as_ref()
                .ok_or_else(|| ExperimentError::workload("the server did not start"))?,
        );
        let client = client(&server).map_err(ExperimentError::workload)?;
        self.load_spans(0, self.scale.production_spans).await?;
        self.spans = self.scale.production_spans;
        let fixture = Fixture {
            first: 0,
            rows: self.scale.production,
        };
        let loader = Sender::native(&client, &[TABLE], fixture)
            .await
            .map_err(ExperimentError::workload)?;
        let loaded = loader
            .closed_loop(
                &Arc::new(AtomicI64::new(0)),
                fixture.rows,
                LOADERS,
                Admission::default(),
            )
            .await;
        if loaded.error_count() > 0 || loaded.rows != fixture.rows.cast_unsigned() {
            return Err(ExperimentError::workload(format!(
                "the read fixture loaded {} of {} rows with errors {:?}",
                loaded.rows, fixture.rows, loaded.errors
            )));
        }
        let cases: Vec<Case> = self
            .experiment
            .reads()
            .iter()
            .filter_map(|(_, read, _)| match read {
                Read::Events(case) => Some(*case),
                _ => None,
            })
            .collect();
        self.bench = Some(Arc::new(Bench::new(&client, fixture, &cases)));
        self.filters = vec![
            (Read::Shredded, Telemetry::shredded_filter(self.spans)),
            (Read::LongTail, Telemetry::long_tail_filter(self.spans)),
        ];
        let mut journey = Ui::new(self.logs.clone(), ui::Arm::DEFAULT);
        journey
            .load(Arc::clone(&server), PRODUCTION_UI_TENANT)
            .await?;
        self.ui = Some(journey);
        super::platform(&server)
            .await
            .map_err(ExperimentError::workload)?
            .publish_scribe()
            .await
            .map_err(|error| ExperimentError::workload(error.to_string()))?;
        Ok(())
    }

    /// Asks `step`'s read once, unlabelled and outside every window, its
    /// answer checked, with a statement no earlier request asked, and
    /// returns its client milliseconds.
    ///
    /// # Errors
    ///
    /// Returns a workload error for a step naming no read, an unloaded
    /// fixture, or the request's failure code.
    async fn cold(&self, step: &Step) -> Result<f64, ExperimentError> {
        let op = step.text("op").unwrap_or_default();
        let read = read_op(op).ok_or_else(|| {
            ExperimentError::workload(format!("step `{}` names no read `{op}`", step.id))
        })?;
        let (bench, question) = self.questions(read)?;
        let (sql, expected) = question(self.sequence.fetch_add(1, Ordering::Relaxed));
        let sent = Instant::now();
        ask(&bench.queries(), sql, &expected)
            .await
            .map_err(|code| {
                ExperimentError::workload(format!("the cold request failed with {code}"))
            })?;
        Ok(sent.elapsed().as_secs_f64() * 1e3)
    }

    /// Runs one `production` window of `step`: its read's closed loop
    /// ([`Isolated::closed`]) or the UI page step ([`Ui`]'s), on rows
    /// wherever the load left them. Before the warmup it reads the layout
    /// and asks the step's one cold request; every window then carries
    /// both and the layout read after it.
    ///
    /// # Errors
    ///
    /// Returns a workload error for an unprepared workload, a failed cold
    /// request, a scrape failure, or the window's own failure.
    async fn production(
        &mut self,
        step: &Step,
        phase: Phase,
        window: Duration,
    ) -> Result<Repetition, ExperimentError> {
        let server = Arc::clone(
            self.server
                .as_ref()
                .ok_or_else(|| ExperimentError::workload("the workload was not prepared"))?,
        );
        let page = step.text("op") == Some(PRODUCTION_UI.0);
        if phase == Phase::Warmup {
            let mut opening = Repetition::default();
            Residence::read(&server)
                .await
                .map_err(ExperimentError::workload)?
                .set(&mut opening, "layout_before");
            let cold = if page {
                self.ui
                    .as_ref()
                    .ok_or_else(|| ExperimentError::workload("the UI journey was not loaded"))?
                    .cold()
                    .await?
            } else {
                self.cold(step).await?
            };
            opening.set("cold_ms", Reading::exact(cold));
            self.opening = Some((step.id.clone(), opening));
        }
        let mut repetition = if page {
            self.ui
                .as_mut()
                .ok_or_else(|| ExperimentError::workload("the UI journey was not loaded"))?
                .measure(step, phase, window)
                .await?
        } else {
            self.closed(step, phase, window).await?
        };
        match &self.opening {
            Some((id, opening)) if *id == step.id => {
                repetition.metrics.extend(opening.metrics.clone());
            }
            _ => {
                return Err(ExperimentError::workload(format!(
                    "step `{}` measured before its cold request",
                    step.id
                )));
            }
        }
        Residence::read(&server)
            .await
            .map_err(ExperimentError::workload)?
            .set(&mut repetition, "layout_after");
        Ok(repetition)
    }

    /// Runs one closed-loop window of `step` for `window` and reads its
    /// server timings, client diagnostics, and server and driver usage.
    ///
    /// Every request carries its case and `phase`; the window admits until
    /// its stop, and its work, seconds, and CPU stop there while requests
    /// then in flight drain, counted late. Every request the server answered
    /// must have exactly one successful server timing in its cohort; the
    /// judged percentiles are that whole cohort's, late ones included. In
    /// `writes-parquet` each write path after the first waits, before its
    /// first warmup, for every earlier row to publish, so no path's server
    /// CPU pays for another path's backlog; a path's 64-client step still
    /// carries its own 1-client backlog. Each write window reads the
    /// publication its CPU interval paid for and the backlog left at its
    /// stop.
    ///
    /// # Errors
    ///
    /// Returns a workload error for an unprepared workload, an undeclared
    /// step, a scrape failure, earlier rows not published within the settle
    /// timeout.
    async fn closed(
        &self,
        step: &Step,
        phase: Phase,
        window: Duration,
    ) -> Result<Repetition, ExperimentError> {
        let Some(server) = &self.server else {
            return Err(ExperimentError::workload("the workload was not prepared"));
        };
        let op = step.text("op").unwrap_or_default();
        let clients = step
            .number("clients")
            .and_then(|clients| usize::try_from(clients).ok())
            .ok_or_else(|| {
                ExperimentError::workload(format!("step `{}` declares no clients", step.id))
            })?;
        if self.experiment == Experiment::WritesParquet
            && phase == Phase::Warmup
            && step.number("clients") == Some(PAIR[0])
            && WriteOp::parse(op).is_some_and(|write| write != WriteOp::ALL[0])
        {
            Residence::settle(server, SETTLE_TIMEOUT)
                .await
                .map_err(ExperimentError::workload)?;
        }
        let read = read_op(op);
        let write = WriteOp::parse(op)
            .and_then(|op| self.senders.iter().find(|(declared, ..)| *declared == op));
        let case = match (read, write) {
            (Some(read), _) => read.case(),
            (None, Some((write, ..))) => write.name(),
            (None, None) => {
                return Err(ExperimentError::workload(format!(
                    "step `{}` names no known op `{op}`",
                    step.id
                )));
            }
        };
        let timings = server.timings().await.map_err(ExperimentError::workload)?;
        let driver_before = wyrd_benchmark::snapshot();
        let (opened, before) = Window::open(server)
            .await
            .map_err(ExperimentError::workload)?;
        let stop = Instant::now() + window;
        let admission = Admission::measured(stop, (case, phase.label()));
        let work = async {
            match (read, write) {
                (Some(read), _) => {
                    let (bench, question) = self.questions(read)?;
                    let outcome = bench
                        .drive_with(clients, admission, &self.sequence, move |sequence| {
                            question(sequence)
                        })
                        .await;
                    Ok((outcome, None))
                }
                (None, Some((write, sender, cursor))) => Ok((
                    sender
                        .closed_loop(cursor, i64::MAX, clients, admission)
                        .await,
                    Some(*write),
                )),
                (None, None) => Err(ExperimentError::workload("unreachable op")),
            }
        };
        let (driven, usage, stopped) = opened
            .measure(server, stop, work)
            .await
            .map_err(ExperimentError::workload)?;
        let (outcome, write) = driven?;
        let mut repetition = Repetition {
            seconds: usage.seconds,
            processes: vec!["wyrd-server".to_owned()],
            server_cpu_seconds: usage.server_cpu_seconds,
            peak_memory_bytes: usage.peak_memory_bytes,
            opening_memory_bytes: usage.opening_memory_bytes,
            memory_interval_ms: PEAK_SAMPLE_INTERVAL_MS,
            driver_cpu_seconds: usage.driver_cpu_seconds,
            ..Repetition::default()
        };
        let boundary = write.map_or("bifrost.query", WriteOp::boundary);
        let cohort = Expected {
            boundary,
            outcome: SUCCESS,
            case,
            phase: phase.label(),
            count: outcome.answered(),
        };
        let population = Population::collect(server, &timings, &[cohort]).await;
        population.validate(&mut repetition, "measured");
        let driver = match write {
            Some(
                WriteOp::Spans
                | WriteOp::WideSpans
                | WriteOp::Logs
                | WriteOp::TenantLogs
                | WriteOp::SkewedLogs,
            ) => {
                let owed = Expected {
                    boundary: OTLP_EXPORT_ROOT,
                    ..cohort
                };
                let driver = Population::collect_driver(&driver_before, &[owed]).await;
                driver.validate(&mut repetition, "measured");
                Some(driver)
            }
            _ => None,
        };
        let reconciled = outcome.error_count() == 0 && outcome.busy == 0;
        set_client_phases(
            &mut repetition,
            driver.as_ref(),
            (case, phase.label()),
            reconciled.then(|| outcome.answered()),
        );
        population.percentiles(
            &mut repetition,
            boundary,
            SUCCESS,
            false,
            &[("p50_ms", 0.5), ("p95_ms", 0.95), ("p99_ms", 0.99)],
        );
        repetition.set(
            "server_failures",
            Reading::count(population.others(boundary, SUCCESS)),
        );
        read_outcome(&mut repetition, &outcome, read);
        repetition.set("drain_seconds", Reading::exact(usage.drain_seconds));
        if read.is_some() {
            let [rows, bytes] = population.scanned_per_query(SUCCESS);
            if self.experiment == Experiment::Parquet
                && (rows.value.is_none() || bytes.value.is_none())
            {
                repetition
                    .invalid
                    .push("the answered queries' scan facts are missing".to_owned());
            }
            repetition.set("scanned_rows_per_query", rows);
            repetition.set("scanned_bytes_per_query", bytes);
        }
        for (_, metric, reading) in self.settled.iter().filter(|(id, ..)| *id == step.id) {
            repetition.set(metric, reading.clone());
        }
        if let Some(write) = write {
            let inserted = stopped.sum(INSERTED, &[]) - before.sum(INSERTED, &[]);
            if inserted <= 0.0 {
                repetition.invalid.push(format!(
                    "no `{}` row reached a memtable in the window",
                    write.name()
                ));
            }
            if !matches!(write, WriteOp::Native | WriteOp::NativeTables) && outcome.wire_bytes == 0
            {
                repetition.invalid.push(format!(
                    "no `{}` OTLP wire byte was acknowledged in the window",
                    write.name()
                ));
            }
            let rows = outcome.rows - outcome.late_rows;
            let wire_bytes = outcome.wire_bytes - outcome.late_wire_bytes;
            repetition.set("rows", Reading::count(rows));
            repetition.set("late_rows", Reading::count(outcome.late_rows));
            repetition.set("retained_mib", Reading::exact(inserted / MIB));
            if matches!(write, WriteOp::Native | WriteOp::NativeTables) {
                for metric in ["wire_bytes", "wire_bytes_per_row"] {
                    repetition.set(
                        metric,
                        Reading::missing("native writes send Arrow IPC, not OTLP"),
                    );
                }
            } else {
                repetition.set("wire_bytes", Reading::count(wire_bytes));
                repetition.set(
                    "wire_bytes_per_row",
                    Reading::exact(
                        wire_bytes.to_f64().unwrap_or(0.0) / rows.max(1).to_f64().unwrap_or(1.0),
                    ),
                );
            }
            set_write_phases(&mut repetition, &population, write, case, phase.label());
            repetition.set(
                "visibility_p99_ms",
                Reading::missing(
                    "L1 measures closed-loop acknowledgement; visibility is judged at L2",
                ),
            );
            repetition.set(
                "storage_ratio",
                Reading::missing(
                    "measured by the `parquet` experiment after its settlement; a write window never waits for publication",
                ),
            );
            let grew = |family: &str| stopped.sum(family, &[]) - before.sum(family, &[]);
            let published = grew(PUBLISHED_FILES);
            repetition.set("published_files", Reading::exact(published));
            repetition.set("published_mib", Reading::exact(grew(PUBLISHED_BYTES) / MIB));
            let per_row =
                |family: &str| Reading::exact(grew(family) / rows.max(1).to_f64().unwrap_or(1.0));
            repetition.set("wal_bytes_per_row", per_row(WAL_BYTES));
            repetition.set("staged_bytes_per_row", per_row(STAGED_BYTES));
            repetition.set("published_bytes_per_row", per_row(PUBLISHED_BYTES));
            repetition.set("wal_syncs", Reading::exact(grew(WAL_SYNCS)));
            repetition.set("stage_syncs", Reading::exact(grew(STAGE_SYNCS)));
            let flushes = grew(FLUSHES);
            repetition.set("flushes", Reading::exact(flushes));
            let members = grew(FLUSH_MEMBERS);
            repetition.set("flush_members", Reading::exact(members));
            repetition.set(
                "members_per_flush",
                if flushes > 0.0 {
                    Reading::exact(members / flushes)
                } else {
                    Reading::missing("no Scribe flush ran in the window")
                },
            );
            for (metric, triggers) in FLUSH_TRIGGERS {
                let by_trigger = |stats: &Metrics| {
                    let counts = stats.by_label(FLUSHES, "trigger");
                    triggers
                        .iter()
                        .map(|trigger| counts.get(*trigger).copied().unwrap_or(0.0))
                        .sum::<f64>()
                };
                repetition.set(
                    metric,
                    Reading::exact(by_trigger(&stopped) - by_trigger(&before)),
                );
            }
            repetition.set(
                "memtable_backlog_mib",
                Reading::exact(
                    (stopped.sum("bifrost_scribe_active_memtable_bytes", &[])
                        + stopped.sum("bifrost_scribe_immutable_memtable_bytes", &[]))
                        / MIB,
                ),
            );
            repetition.set(
                "staged_backlog_mib",
                Reading::exact(stopped.sum("bifrost_scribe_staging_live_bytes", &[]) / MIB),
            );
            if published <= 0.0 {
                repetition.observations.push(format!(
                    "no Parquet file was published in the `{}` window, so its server CPU includes no publication cost",
                    write.name()
                ));
            }
        }
        Ok(repetition)
    }
}

/// Scribe's counter of Parquet files published.
const PUBLISHED_FILES: &str = "bifrost_scribe_publication_files_total";

/// Scribe's counter of Parquet bytes published.
const PUBLISHED_BYTES: &str = "bifrost_scribe_publication_bytes_total";

/// Scribe's counter of WAL record bytes appended.
const WAL_BYTES: &str = "bifrost_scribe_wal_append_bytes_total";

/// Scribe's counter of encoded staged-run bytes written.
const STAGED_BYTES: &str = "bifrost_scribe_persistence_encoded_bytes_total";

/// Scribe's counter of WAL `fdatasync` calls; a sync an earlier one covered
/// is not counted.
const WAL_SYNCS: &str = "bifrost_scribe_wal_fsync_total";

/// Scribe's counter of staged file and directory fsyncs.
const STAGE_SYNCS: &str = "bifrost_scribe_stage_fsyncs_total";

/// Scribe's counter of flushes, by the trigger that selected them.
const FLUSHES: &str = "bifrost_scribe_flush_total";

/// Scribe's counter of members those flushes froze, by trigger.
const FLUSH_MEMBERS: &str = "bifrost_scribe_flush_members_total";

/// Each `flushes_<trigger>` reading and the server trigger labels it sums:
/// a whole-shard rotation's byte thresholds count as `size`.
const FLUSH_TRIGGERS: [(&str, &[&str]); 4] = [
    ("flushes_age", &["age"]),
    (
        "flushes_size",
        &[
            "size",
            "wal_encoded",
            "wal_uncompressed",
            "memtable_json",
            "memtable_arrow",
        ],
    ),
    ("flushes_pressure", &["pressure"]),
    ("flushes_wal_cap", &["wal_cap"]),
];

/// Bytes per MiB.
pub const MIB: f64 = 1_048_576.0;

/// Server counters the span-time pruning check compares: files and row
/// groups scanned.
const SCANNED: [&str; 2] = [
    "oracle_query_files_scanned_total",
    "oracle_query_row_groups_scanned_total",
];

/// Asks `question` once against the settled `server` and returns the
/// [`SCANNED`] counts it added.
///
/// # Errors
///
/// Returns the scrape failure or the query's error code, including a wrong
/// answer.
async fn scanned(
    server: &LocalServer,
    bench: &Bench,
    (sql, expected): (String, Rows),
) -> Result<[f64; 2], String> {
    let before = server.metrics().await.map_err(|error| error.to_string())?;
    ask(&bench.queries(), sql, &expected).await?;
    let after = server.metrics().await.map_err(|error| error.to_string())?;
    Ok(SCANNED.map(|family| after.sum(family, &[]) - before.sum(family, &[])))
}

/// Sets each [`WRITE_PHASES`] phase, then the OTLP decode phase, at each
/// [`PHASE_STATISTICS`] statistic, milliseconds, over the window's
/// successful observations of the phase's boundary from the step's own
/// `case` requests admitted in `phase`; the server's own appends, such as
/// audit publication, are unlabelled and excluded. A phase the window did
/// not time is missing with its reason; phases are diagnostic, so that never
/// makes the repetition invalid.
fn set_write_phases(
    repetition: &mut Repetition,
    population: &Population,
    write: WriteOp,
    case: &str,
    phase: &str,
) {
    let population = population.only(case, phase);
    let decode = write
        .decode_boundary()
        .ok_or("native writes send Arrow IPC, timed as Scribe's `decode`");
    for (phase, boundary) in WRITE_PHASES
        .into_iter()
        .map(|(phase, boundary)| (phase, Ok(boundary)))
        .chain([(OTLP_DECODE_PHASE, decode)])
    {
        let distribution =
            boundary.map(|boundary| population.elapsed(boundary, SUCCESS).ok_or(boundary));
        for (statistic, q) in PHASE_STATISTICS {
            repetition.set(
                &format!("phase_{phase}_{statistic}_ms"),
                match &distribution {
                    Err(reason) => Reading::missing(*reason),
                    Ok(Err(boundary)) => {
                        Reading::missing(format!("no successful `{boundary}` time in the window"))
                    }
                    Ok(Ok(distribution)) => Reading::quantile(distribution, q, NANOS_PER_MS),
                },
            );
        }
    }
}

/// Sets the driver's [`OTLP_DRIVER_ROOT`] diagnostics from the `driver`
/// population of the `(case, phase)` cohort, each component's count checked
/// against `answered` when given; without one, a step that sends no OTLP
/// export, they are inapplicable.
fn set_client_phases(
    repetition: &mut Repetition,
    driver: Option<&Population>,
    cohort: (&str, &str),
    answered: Option<u64>,
) {
    if let Some(driver) = driver {
        driver.diagnose_roots(repetition, cohort, &[OTLP_DRIVER_ROOT], answered);
        return;
    }
    let (root, _, components) = OTLP_DRIVER_ROOT;
    let observation = format!("{}.{root}", Role::Driver.name());
    let reason = "only an OTLP write step times its driver's exports";
    repetition.inapplicable(&observation, reason);
    for component in components {
        repetition.inapplicable(&format!("{observation}.{component}"), reason);
    }
}

/// Sets the client readings every closed-loop step shares: requests
/// completed by the stop and late, errors, diagnostic client round-trip
/// percentiles, and, for a `read`, measured and wrong queries.
fn read_outcome(repetition: &mut Repetition, outcome: &Outcome, read: Option<Read>) {
    let wrong = outcome.errors.get(WRONG_RESULT).copied().unwrap_or(0);
    let requests = outcome.measured();
    repetition.set("requests", Reading::count(requests));
    repetition.set("late_requests", Reading::count(outcome.late));
    repetition.set("errors", Reading::count(outcome.error_count()));
    repetition.set("busy_retries", Reading::count(outcome.busy));
    for (id, q) in [
        ("client_p50_ms", 0.5),
        ("client_p95_ms", 0.95),
        ("client_p99_ms", 0.99),
    ] {
        repetition.set(id, Reading::percentile(&outcome.latencies_us, q, 1e3));
    }
    if let Some(read) = read {
        repetition.set("queries", Reading::count(requests));
        repetition.set("wrong_results", Reading::count(wrong));
        if read == Read::Events(Case::FullScan) {
            repetition.set(
                "p99_ms",
                Reading::missing("p95 only: a full-scan window holds too few samples for a p99"),
            );
        }
    }
}

/// The `parquet` settled-state facts of the settled `server`, in
/// [`SETTLED`] order: the span shredding and span-time pruning judgments
/// over its `spans` spans, then each write path's storage ratio from its
/// `samples` (path, table bytes before, inserted Arrow bytes, outcome),
/// then each OTLP path's compression: the sample's acknowledged input bytes
/// per published Parquet byte.
async fn settled(
    server: &LocalServer,
    bench: &Bench,
    spans: i64,
    samples: Vec<(WriteOp, u64, f64, Outcome)>,
) -> Vec<(&'static str, &'static str, Reading)> {
    let root = server.storage_dir();
    let judged = |outcome: Result<String, String>| match outcome {
        Ok(summary) => {
            tracing::info!(%summary, "settled check passed");
            (Reading::count(0), Reading::count(1))
        }
        Err(summary) => {
            tracing::warn!(%summary, "settled check failed");
            (Reading::count(1), Reading::count(0))
        }
    };
    let (shredding, _) = judged(telemetry::judge_shredding(&table_files(
        &root,
        telemetry::TABLE,
    )));
    let all = scanned(server, bench, Telemetry::all_spans(spans)).await;
    let window = scanned(
        server,
        bench,
        Telemetry {
            spans: crate::query::WRITE_FIXTURE_ROWS,
            wide: false,
        }
        .span_window(spans),
    )
    .await;
    let pruned = match (all, window) {
        (Ok(all), Ok(window)) => judged(telemetry::judge_pruning(all, window)).1,
        (Err(code), _) | (_, Err(code)) => {
            Reading::missing(format!("a pruning query failed with `{code}`"))
        }
    };
    let mut facts = vec![shredding, pruned];
    let mut compression = Vec::new();
    for (op, _) in SPLIT {
        let sampled = samples.iter().find(|(sampled, ..)| *sampled == op);
        // `ratio` of the sample's published table growth, its inserted Arrow
        // bytes, and its outcome, or why the sample cannot give one.
        let settled = |ratio: fn(f64, f64, &Outcome) -> f64| {
            sampled.map_or_else(
                || Reading::missing("the path's storage sample was not taken"),
                |(_, stored, inserted, sample)| {
                    let stored = parquet_bytes(&root, op.table())
                        .saturating_sub(*stored)
                        .to_f64()
                        .unwrap_or(f64::MAX);
                    let sent = sample.wire_bytes.to_f64().unwrap_or(0.0);
                    if sample.error_count() > 0 {
                        Reading::missing(format!(
                            "the storage sample failed with {:?}",
                            sample.errors
                        ))
                    } else if *inserted > 0.0
                        && stored > 0.0
                        && (op == WriteOp::Native || sent > 0.0)
                    {
                        Reading::exact(ratio(stored, *inserted, sample))
                    } else {
                        Reading::missing("the storage sample sent, inserted, or published no bytes")
                    }
                },
            )
        };
        facts.push(settled(|stored, inserted, _| stored / inserted));
        if op != WriteOp::Native {
            compression.push(settled(|stored, _, sample| {
                sample.wire_bytes.to_f64().unwrap_or(0.0) / stored
            }));
        }
    }
    facts.extend(compression);
    SETTLED
        .iter()
        .zip(facts)
        .map(|((step, metric, ..), reading)| (*step, *metric, reading))
        .collect()
}

#[async_trait]
impl Workload for Isolated {
    /// Starts the server, registers each write path, then loads the
    /// experiment's fixtures and computes the exact answers; a write
    /// experiment loads nothing more.
    ///
    /// `production` starts under production settings with a second tenant
    /// for the UI journey and runs [`Isolated::prepare_production`].
    /// `hot` runs [`Isolated::prepare_hot`]. `parquet` loads [`Scale::spans`]
    /// spans, then the standard events fixture of [`Scale::standard`] rows;
    /// it first loads [`Scale::storage`]
    /// fresh native and logs rows, each alone, settles everything once, and
    /// reads the settled-state facts ([`SETTLED`]): each path's storage
    /// ratio, its table's growth in published Parquet bytes over the
    /// `INSERTED` delta of its own load (the span fixture is the spans
    /// sample), the span shredding judgment, and the span-time pruning
    /// judgment.
    ///
    /// # Errors
    ///
    /// Returns a workload error for an uncreatable log directory, a server
    /// or registration failure, a scrape failure, a fixture that loaded short or with errors, a
    /// failed platform sign-in or `hot` stage, or rows not published within
    /// the settle timeout. A started server is kept so [`Workload::finish`] stops it;
    /// rows already written stay in the server; nothing is retried.
    async fn prepare(&mut self) -> Result<(), ExperimentError> {
        std::fs::create_dir_all(&self.logs).map_err(ExperimentError::workload)?;
        let (tenants, ops) = if self.experiment.writes() {
            (
                WriteOp::tenants(&self.writes, self.tenants),
                self.writes.clone(),
            )
        } else if self.experiment == Experiment::Production {
            (PRODUCTION_UI_TENANT + 1, vec![WriteOp::Spans])
        } else {
            (1, SPLIT.map(|(op, _)| op).to_vec())
        };
        let server = start(self.experiment.env(), tenants)
            .await
            .map_err(ExperimentError::workload)?;
        let senders = match clients(&server) {
            Ok(clients) => {
                let rows_per_day = if self.experiment.writes() {
                    WRITE_EVENT_ROWS_PER_DAY
                } else {
                    WRITE_FIXTURE_ROWS
                };
                lanes(&clients, &ops, rows_per_day, self.tenants).await
            }
            Err(error) => Err(error),
        };
        self.server = Some(Arc::new(server));
        self.senders = senders.map_err(ExperimentError::workload)?;
        if self.experiment.writes() {
            return Ok(());
        }
        if self.experiment == Experiment::Production {
            return self.prepare_production().await;
        }
        if self.experiment == Experiment::Hot {
            return self.prepare_hot().await;
        }
        let server = self
            .server
            .as_ref()
            .ok_or_else(|| ExperimentError::workload("the server did not start"))?;
        let client = client(server).map_err(ExperimentError::workload)?;
        let root = server.storage_dir();
        let mut samples = Vec::new();
        for (op, sender, cursor) in &self.senders {
            let rows = match op {
                WriteOp::Spans => self.scale.spans,
                WriteOp::Native | WriteOp::Logs => self.scale.storage,
                WriteOp::WideSpans
                | WriteOp::TenantLogs
                | WriteOp::SkewedLogs
                | WriteOp::NativeTables => continue,
            };
            let stored = parquet_bytes(&root, op.table());
            let before = server.metrics().await.map_err(ExperimentError::workload)?;
            let end = cursor.load(Ordering::Relaxed) + rows;
            let sample = sender
                .closed_loop(cursor, end, LOADERS, Admission::default())
                .await;
            cursor.store(end, Ordering::Relaxed);
            let after = server.metrics().await.map_err(ExperimentError::workload)?;
            if *op == WriteOp::Spans {
                if sample.error_count() > 0 || sample.rows != rows.cast_unsigned() {
                    return Err(ExperimentError::workload(format!(
                        "the span fixture loaded {} of {rows} spans with errors {:?}",
                        sample.rows, sample.errors
                    )));
                }
                self.spans = end;
            }
            let inserted = after.sum(INSERTED, &[]) - before.sum(INSERTED, &[]);
            samples.push((*op, stored, inserted, sample));
        }
        let fixture = Fixture {
            first: 0,
            rows: self.scale.standard,
        };
        let loader = Sender::native(&client, &[TABLE], fixture)
            .await
            .map_err(ExperimentError::workload)?;
        let loaded = loader
            .closed_loop(
                &Arc::new(AtomicI64::new(0)),
                fixture.rows,
                LOADERS,
                Admission::default(),
            )
            .await;
        if loaded.error_count() > 0 || loaded.rows != fixture.rows.cast_unsigned() {
            return Err(ExperimentError::workload(format!(
                "the read fixture loaded {} of {} rows with errors {:?}",
                loaded.rows, fixture.rows, loaded.errors
            )));
        }
        let cases: Vec<Case> = self
            .experiment
            .reads()
            .iter()
            .filter_map(|(_, read, _)| match read {
                Read::Events(case) => Some(*case),
                _ => None,
            })
            .collect();
        let bench = Arc::new(Bench::new(&client, fixture, &cases));
        self.filters = vec![
            (Read::Shredded, Telemetry::shredded_filter(self.spans)),
            (Read::LongTail, Telemetry::long_tail_filter(self.spans)),
        ];
        Residence::settle(server, SETTLE_TIMEOUT)
            .await
            .map_err(ExperimentError::workload)?;
        crate::query::format::wait_for_promotion_and_disable_compaction(
            server,
            &crate::query::format::PARQUET_READ_TABLES,
            crate::query::format::DataFormat::expected_for_arm(),
            SETTLE_TIMEOUT,
        )
        .await
        .map_err(ExperimentError::workload)?;
        self.settled = settled(server, &bench, self.spans, samples).await;
        self.bench = Some(bench);
        Ok(())
    }
    /// Reads the server's outstanding publication and maintenance work
    /// ([`LocalServer::outstanding`]) before teardown; none before the
    /// server started.
    async fn outstanding(
        &mut self,
    ) -> std::result::Result<Option<serde_json::Value>, ExperimentError> {
        match &self.server {
            Some(server) => server
                .outstanding()
                .await
                .map(Some)
                .map_err(ExperimentError::workload),
            None => Ok(None),
        }
    }

    /// The server's PID, once it runs.
    fn processes(&self) -> Vec<u32> {
        self.server
            .as_deref()
            .and_then(LocalServer::pid)
            .into_iter()
            .collect()
    }

    fn heap_profile_url(&self) -> Option<String> {
        self.server.as_deref().map(LocalServer::heap_profile_url)
    }

    /// Runs one closed-loop window of `step`; a warmup runs the same work.
    /// A `production` step also reads its cold request and layout
    /// ([`Isolated::production`]).
    ///
    /// # Errors
    ///
    /// Returns a workload error for an unprepared workload, an undeclared
    /// step, or a scrape failure. A cancelled window aborts its client tasks
    /// and their requests.
    async fn measure(
        &mut self,
        step: &Step,
        phase: Phase,
        window: Duration,
    ) -> Result<Repetition, ExperimentError> {
        if self.experiment == Experiment::Production {
            return self.production(step, phase, window).await;
        }
        self.closed(step, phase, window).await
    }

    /// Drops the senders, queries and `production`'s UI journey, then stops
    /// the server and keeps its log. The stop runs inside this future: `SIGTERM`, a bounded
    /// wait that yields while the server drains, and the log copy.
    ///
    /// # Errors
    ///
    /// Returns a workload error when the server exits unsuccessfully or
    /// outlives its stop grace (it is then killed), or its log cannot be
    /// copied. An unstarted workload finishes without error.
    async fn finish(&mut self) -> Result<(), ExperimentError> {
        self.senders.clear();
        self.bench = None;
        self.halves.clear();
        if let Some(mut journey) = self.ui.take() {
            journey.finish().await?;
        }
        let Some(server) = self.server.take() else {
            return Ok(());
        };
        let server = Arc::into_inner(server)
            .ok_or_else(|| ExperimentError::workload("the server is still shared at teardown"))?;
        server
            .stop(&self.logs.join("server.log"))
            .await
            .map(|_| ())
            .map_err(ExperimentError::workload)
    }
}

#[cfg(test)]
mod tests {
    //! Proof that write steps read their phases from the real collector.

    use std::time::Duration;

    use wyrd_benchmark as timing;
    use wyrd_testing::capacity::{Expected, Population};
    use wyrd_testing::experiment::Repetition;

    use super::{set_client_phases, set_write_phases};
    use crate::query::WriteOp;

    /// A native append's recorded Scribe phases read back with their one
    /// sample while an unlabelled server append is excluded, an untimed
    /// phase is missing with its boundary, and OTLP
    /// decode is labelled unavailable for native writes, never fabricated.
    ///
    /// # Panics
    /// Panics when a phase reading's samples, bounds, or reason are wrong.
    #[test]
    fn write_phases_read_back_with_populations_and_labelled_gaps() {
        timing::install().expect("the benchmark recorder installs");
        let before = timing::snapshot();
        let _registry = tracing::subscriber::set_default(tracing_subscriber::registry());
        let request = tracing::info_span!("request");
        let mut headers = http::HeaderMap::new();
        headers.insert(
            timing::CASE_HEADER,
            http::HeaderValue::from_static("native-write"),
        );
        headers.insert(
            timing::PHASE_HEADER,
            http::HeaderValue::from_static("repetition-1"),
        );
        timing::label_request(&request, &headers);
        for (span, sync) in [(request, 3), (tracing::Span::none(), 90)] {
            wyrd_benchmark::record_timing_parts(
                &span,
                "bifrost.scribe.write",
                "success",
                Duration::from_millis(4),
                None,
                &[("bifrost.scribe.write.wal_sync", Duration::from_millis(sync))],
            );
        }
        let population = Population::between(&before, timing::snapshot()).expect("one process");
        let mut repetition = Repetition::default();
        set_write_phases(
            &mut repetition,
            &population,
            WriteOp::Native,
            "native-write",
            "repetition-1",
        );

        let sync = repetition.reading("phase_wal_sync_p99_ms");
        assert_eq!(sync.samples, Some(1));
        assert!(
            sync.value.is_some_and(|ms| (3.0..3.1).contains(&ms)),
            "{sync:?}"
        );
        assert_eq!(repetition.reading("phase_scribe_p50_ms").samples, Some(1));
        assert_eq!(
            repetition
                .reading("phase_admission_p50_ms")
                .reason
                .as_deref(),
            Some("no successful `bifrost.scribe.write.admission` time in the window")
        );
        let decode = repetition.reading("phase_otlp_decode_p99_ms");
        assert_eq!((decode.value, decode.samples), (None, None));
        assert!(
            decode
                .reason
                .is_some_and(|reason| reason.contains("Arrow IPC"))
        );
        assert!(repetition.invalid.is_empty());
    }

    /// An OTLP write step's driver export phases read back from the
    /// driver's own recorder, one sample each, while a step without driver
    /// exports marks them inapplicable rather than missing evidence.
    ///
    /// # Panics
    /// Panics when a phase reading's samples or bounds are wrong, or a
    /// native write's reason is not inapplicability.
    #[tokio::test]
    async fn otlp_client_phases_read_back_from_the_driver_recorder() {
        timing::install().expect("the benchmark recorder installs");
        let before = timing::snapshot();
        let cohort = ("otlp-logs", "repetition-1");
        let mut export = timing::Observation::start(crate::query::run::OTLP_EXPORT_ROOT, || {
            timing::Cohort::of(Some(cohort.0), Some(cohort.1))
        });
        export.component("build", Duration::from_millis(2));
        export.component("token", Duration::from_micros(5));
        export.component("export", Duration::from_millis(30));
        export.finish(timing::SUCCESS);
        let expected = Expected {
            boundary: crate::query::run::OTLP_EXPORT_ROOT,
            outcome: timing::SUCCESS,
            case: cohort.0,
            phase: cohort.1,
            count: 1,
        };
        let driver = Population::collect_driver(&before, &[expected]).await;

        let mut repetition = Repetition::default();
        set_client_phases(&mut repetition, Some(&driver), cohort, Some(1));
        let wait = repetition.reading("diagnostic.driver.client.otlp.export.export.p50_us");
        assert_eq!(wait.samples, Some(1), "{wait:?}");
        assert!(
            wait.value
                .is_some_and(|us| (29_000.0..31_000.0).contains(&us)),
            "{wait:?}"
        );
        let build = repetition.reading("diagnostic.driver.client.otlp.export.build.count");
        assert_eq!(build.value, Some(1.0), "{build:?}");
        assert!(repetition.invalid.is_empty(), "{:?}", repetition.invalid);

        let mut native = Repetition::default();
        set_client_phases(&mut native, None, cohort, None);
        let build = native.reading("diagnostic.driver.client.otlp.export.build.p50_us");
        assert!(
            build
                .reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with("inapplicable")),
            "{build:?}"
        );
        assert!(native.invalid.is_empty(), "{:?}", native.invalid);
    }
}
