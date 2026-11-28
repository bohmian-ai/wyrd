//! Real-path proofs that each engine's benchmark measurement belongs to the
//! work it claims: every engine's own plan drives the release server through
//! the shared runner on a real clock, and independent references (the
//! declared window, a known driver spin, a known server scrape loop, the
//! client's own round trips, and the server's own row counter) bound what the
//! record keeps. Each check is a function a deliberately wrong substitution
//! must trip.
//!
//! Needs `mise run bench:build`, the repository Postgres wrapper, and a quiet
//! host; see each test for its command.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use wyrd_testing::experiment::{
    Engine, ExperimentError, Level, Options, Phase, Record, Repetition, Status, Step, StepRecord,
    Timing, Verdict, Workload, run,
};
use wyrd_testing::release_server::{HostLoad, METRICS_PORT, Metrics};

use super::{line, repository};
use crate::levels::{self, Context, Plan};
use crate::{gateway, query, verification};

/// Each measured window.
const WINDOW: Duration = Duration::from_secs(3);

/// The window's stop fires on a millisecond timer before the stop scrape
/// starts; 50 ms covers that and scheduling on a quiet host.
const WINDOW_SLACK_SECONDS: f64 = 0.05;

/// The known CPU work the driver adds, on its own thread, in the second
/// repetition.
const SPIN: Duration = Duration::from_secs(1);

/// A thread spinning on a quiet host is charged at least this share of its
/// wall time; the spin starts a few milliseconds before the window opens.
const SPIN_FLOOR: f64 = 0.8;

/// Two 10 ms CPU accounting ticks, one at each end of a reading.
const TICKS_SECONDS: f64 = 0.02;

/// How much one process's CPU per unit of work may differ between two equal
/// one-client windows, as a share of it.
const DRIFT: f64 = 0.25;

/// Least share of a sequential benchmark snapshot read's round trip the
/// server spends serializing it on CPU: the snapshot is serialized in
/// memory, and loopback transfer and the driver's read take the rest.
const SCRAPE_FLOOR: f64 = 0.3;

/// Bytes per MiB.
const MIB: f64 = 1_048_576.0;

/// The server's row counter, incremented once a memtable accepts rows of
/// any table.
const ROWS_INSERTED: &str = "bifrost_scribe_memtable_rows_inserted_total";

/// Items staged on the server's Scribe outbox and not yet written, such as
/// the audit row each permission decision stages after its request answered.
const OUTBOX_PENDING: &str = "outbox_pending";

/// How long the Scribe outbox may take to write what a window staged.
const SETTLE: Duration = Duration::from_secs(10);

/// How often a settling scrape polls the outbox.
const SETTLE_POLL: Duration = Duration::from_millis(10);

/// Computes on this thread for `length`.
pub fn burn(length: Duration) {
    let started = std::time::Instant::now();
    let mut state = 0_u64;
    while started.elapsed() < length {
        state = std::hint::black_box(
            state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1),
        );
    }
}

/// Reads the server's benchmark snapshot as metrics, or `None` when it does
/// not answer or its snapshot is incomplete ([`Metrics::of_snapshot`]).
async fn scrape() -> Option<Metrics> {
    let url = format!("http://127.0.0.1:{METRICS_PORT}/benchmark/snapshot");
    let response = reqwest::get(url).await.ok()?.error_for_status().ok()?;
    Metrics::of_snapshot(&response.json().await.ok()?).ok()
}

/// Scrapes once the server's Scribe outbox holds nothing pending, so every
/// row a window's requests staged is in the memtable counters, or `None`
/// when the server does not answer or the outbox does not settle within
/// [`SETTLE`].
async fn settled_scrape() -> Option<Metrics> {
    let deadline = Instant::now() + SETTLE;
    loop {
        let metrics = scrape().await?;
        if metrics.sum(OUTBOX_PENDING, &["outbox=\"scribe\""]) == 0.0 {
            return Some(metrics);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(SETTLE_POLL).await;
    }
}

/// Reads the benchmark snapshot one request after another for `length` and
/// returns the seconds the requests were in flight.
async fn scrape_loop(length: Duration) -> f64 {
    let url = format!("http://127.0.0.1:{METRICS_PORT}/benchmark/snapshot");
    let client = reqwest::Client::new();
    let end = Instant::now() + length;
    let mut busy = Duration::ZERO;
    while Instant::now() < end {
        let sent = Instant::now();
        if let Ok(response) = client.get(&url).send().await {
            let _ = response.bytes().await;
        }
        busy += sent.elapsed();
    }
    busy.as_secs_f64()
}

/// What the wrapper saw around one measured call.
#[derive(Debug, Clone)]
struct Observed {
    /// The step measured.
    step: String,
    /// The phase measured.
    phase: Phase,
    /// Rows the server's memtables accepted from just before to just after
    /// the call, when both scrapes answered.
    rows_inserted: Option<f64>,
    /// Seconds the scrape loop kept requests in flight, when it ran.
    scraping: Option<f64>,
}

/// The engine's real workload with the controls of each one-client
/// repetition: none in the first, [`SPIN`] of driver CPU in the second,
/// and a sequential server scrape loop over the window in the third.
struct Controlled {
    /// The engine's production workload.
    inner: Box<dyn Workload>,
    /// Every measured call's observation, in order.
    observed: Arc<Mutex<Vec<Observed>>>,
}

/// Whether `step` runs one client.
fn one_client(step: &str) -> bool {
    step.rsplit(['-', '.']).next() == Some("c1")
}

#[async_trait]
impl Workload for Controlled {
    async fn prepare(&mut self) -> Result<(), ExperimentError> {
        self.inner.prepare().await
    }

    fn processes(&self) -> Vec<u32> {
        self.inner.processes()
    }

    fn heap_profile_url(&self) -> Option<String> {
        self.inner.heap_profile_url()
    }

    async fn measure(
        &mut self,
        step: &Step,
        phase: Phase,
        window: Duration,
    ) -> Result<Repetition, ExperimentError> {
        let controlled = one_client(&step.id);
        let before = settled_scrape().await;
        let spin = (controlled && phase == Phase::Repetition(1))
            .then(|| tokio::task::spawn_blocking(|| burn(SPIN)));
        let scraping = (controlled && phase == Phase::Repetition(2))
            .then(|| tokio::spawn(scrape_loop(window)));
        let repetition = self.inner.measure(step, phase, window).await;
        if let Some(spin) = spin {
            spin.await.map_err(ExperimentError::workload)?;
        }
        let scraping = match scraping {
            Some(scraping) => Some(scraping.await.map_err(ExperimentError::workload)?),
            None => None,
        };
        let after = settled_scrape().await;
        let rows_inserted = before
            .zip(after)
            .map(|(before, after)| after.sum(ROWS_INSERTED, &[]) - before.sum(ROWS_INSERTED, &[]));
        self.observed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Observed {
                step: step.id.clone(),
                phase,
                rows_inserted,
                scraping,
            });
        repetition
    }

    async fn finish(&mut self) -> Result<(), ExperimentError> {
        self.inner.finish().await
    }
}

/// One engine run through the shared runner, read back from its published
/// record, with the wrapper's observations.
struct Measured {
    /// The record read back from disk.
    record: Record,
    /// Every measured call's observation.
    observed: Vec<Observed>,
    /// Where the timing evidence was kept.
    artifacts: PathBuf,
}

/// The DBA's per-database setup `with-test-postgres.sh` performs on `wyrd`.
const DATABASE_SETUP: &str =
    include_str!("../../../../../../../scripts/postgres/test-database-setup.sql");

/// Recreates the wrapper's `wyrd` database empty, owned by the platform login
/// and with the DBA's setup, as `with-test-postgres.sh` hands it over, so each
/// release server migrates and serves a fresh database as one CLI run does.
///
/// # Panics
///
/// Panics when the wrapper's admin URL is unset or the database cannot be
/// dropped, created, or set up.
async fn fresh_database() {
    let admin =
        std::env::var("WYRD_TEST_DATABASE_ADMIN_URL").expect("the Postgres wrapper's admin URL");
    let mut maintenance = url::Url::parse(&admin).expect("admin URL");
    maintenance.set_path("/postgres");
    let pool = sqlx::PgPool::connect(maintenance.as_str())
        .await
        .expect("maintenance database");
    for statement in [
        "DROP DATABASE IF EXISTS wyrd WITH (FORCE)",
        "CREATE DATABASE wyrd OWNER wyrd_platform",
    ] {
        sqlx::raw_sql(statement)
            .execute(&pool)
            .await
            .expect(statement);
    }
    pool.close().await;
    let pool = sqlx::PgPool::connect(&admin)
        .await
        .expect("fresh wyrd database");
    sqlx::raw_sql(DATABASE_SETUP)
        .execute(&pool)
        .await
        .expect("database setup");
    pool.close().await;
}

/// Runs `engine`'s smoke-scale plan at `level` from `rest` through the
/// shared runner with the wrapper's controls, three [`WINDOW`]s per L1 step,
/// publishes the record, and reads it back. Each run starts from a
/// [`fresh_database`], with the driver's benchmark recorder started as
/// `l1`/`l2` start it.
///
/// # Panics
///
/// Panics when another recorder is installed, the plan cannot be declared,
/// the record does not read back unchanged, or the smoke is not VALID.
async fn measured(
    engine: Engine,
    level: Level,
    rest: &[&str],
    directory: &std::path::Path,
) -> Measured {
    crate::start_benchmark().expect("the only recorder");
    fresh_database().await;
    let root = repository();
    let mut arguments = line(rest);
    arguments.extend(["--smoke".to_owned(), "--allow-dirty".to_owned()]);
    let context = Context {
        level,
        arguments: &arguments,
        root: &root,
    };
    let base = levels::base(engine, &context).expect("base declaration");
    let Plan {
        mut declaration,
        workload,
    } = match engine {
        Engine::Bifrost => query::plan(&context, base),
        Engine::Verification => verification::plan(&context, base),
        Engine::Gateway => gateway::plan(&context, base),
    }
    .expect("plan");
    levels::smoke(&mut declaration);
    if level == Level::One {
        declaration.timing = Timing {
            warmup_seconds: 1,
            repetition_seconds: WINDOW.as_secs(),
            repetitions: 3,
            budget_seconds: 1_200,
            minimum_seconds: 0,
            phases: None,
        };
    }
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut workload = Controlled {
        inner: workload,
        observed: Arc::clone(&observed),
    };
    let artifacts = directory.join(format!("{}-{}", engine.name(), declaration.experiment));
    let options = Options {
        artifacts: artifacts.clone(),
        profile: None,
        interrupt: CancellationToken::new(),
        setup_spent: Duration::ZERO,
    };
    let record = run(
        declaration.seal(),
        &mut workload,
        HostLoad::sample,
        &options,
    )
    .await;
    let path = record.publish(directory).expect("publish");
    let read = Record::read(&path).expect("read back");
    assert_eq!(read.render(), record.render());
    assert_eq!(read.verdict, Verdict::Valid, "{}", read.render());
    let observed = observed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Measured {
        record: read,
        observed,
        artifacts,
    }
}

/// Whether `observed` lies in its reference `[low, high]`, naming `what`
/// when it does not.
fn within(what: &str, observed: f64, low: f64, high: f64) -> Result<(), String> {
    if (low..=high).contains(&observed) {
        Ok(())
    } else {
        Err(format!(
            "{what} read {observed}, outside its reference [{low}, {high}]"
        ))
    }
}

/// A repetition's present value of `id`.
fn value(repetition: &Repetition, id: &str) -> Result<f64, String> {
    repetition
        .reading(id)
        .value
        .ok_or_else(|| format!("`{id}` is missing: {:?}", repetition.reading(id)))
}

/// The engine's names for a window's completed work and its completions
/// after the stop.
const fn work_names(engine: Engine) -> (&'static str, &'static str) {
    match engine {
        Engine::Verification => ("verifications", "verifications_after_window"),
        Engine::Bifrost | Engine::Gateway => ("requests", "late_requests"),
    }
}

/// The window lasted the declared [`WINDOW`] on the real clock.
fn window_matches(repetition: &Repetition) -> Result<(), String> {
    let window = WINDOW.as_secs_f64();
    within(
        "window seconds",
        repetition.seconds,
        window,
        window + WINDOW_SLACK_SECONDS,
    )
}

/// The server's median lies inside the client's own median round trip: each
/// server observation is one client call's server part, so the server's
/// order statistics never exceed the client's.
fn client_bounds_server(repetition: &Repetition) -> Result<(), String> {
    let server = repetition.reading("p50_ms");
    let lower = server
        .above
        .or(server.value)
        .ok_or_else(|| format!("server p50 is missing: {server:?}"))?;
    let client = value(repetition, "client_p50_ms")?;
    within("server p50 lower bound", lower, 0.0, client)
}

/// Every completed call, in the window or after it, is one recorded server
/// observation of its case and phase.
fn population_reconciles(engine: Engine, repetition: &Repetition) -> Result<(), String> {
    let (work, late) = work_names(engine);
    let calls = value(repetition, work)? + value(repetition, late)?;
    let mut boundaries = std::collections::BTreeMap::<&str, u64>::new();
    for cohort in &repetition.reconciliation {
        *boundaries.entry(cohort.boundary.as_str()).or_default() += cohort.recorded;
    }
    if boundaries.is_empty() {
        return Err("no server timing boundary was reconciled".to_owned());
    }
    boundaries.into_iter().try_for_each(|(boundary, recorded)| {
        within(
            &format!("`{boundary}` recorded observations"),
            recorded as f64,
            calls,
            calls,
        )
    })
}

/// The rows an error-free write window acknowledged, in the window and
/// after it, plus the one audit row each authorized request's permission
/// decision stages, are the rows the server's memtables accepted around it
/// once its outbox settled. A failed request still stages its audit row, so
/// a window with errors has no exact reference.
fn rows_match_the_server(repetition: &Repetition, inserted: f64) -> Result<(), String> {
    within("write errors", value(repetition, "errors")?, 0.0, 0.0)?;
    let rows = value(repetition, "rows")?
        + value(repetition, "late_rows")?
        + value(repetition, "requests")?
        + value(repetition, "late_requests")?;
    within("server rows inserted", inserted, rows, rows)
}

/// The spun repetition's driver CPU exceeds the plain one's by the known
/// spin and, where the server's CPU is `proportional` to its work, the
/// server's CPU per unit of work does not absorb it.
fn spin_is_driver_cpu(
    engine: Engine,
    proportional: bool,
    plain: &Repetition,
    spun: &Repetition,
) -> Result<(), String> {
    let driver = |repetition: &Repetition| {
        repetition
            .driver_cpu_seconds
            .ok_or_else(|| "driver CPU is missing".to_owned())
    };
    let spin = SPIN.as_secs_f64();
    within(
        "spin driver CPU",
        driver(spun)? - driver(plain)?,
        spin * SPIN_FLOOR,
        spin + TICKS_SECONDS + DRIFT * driver(plain)?,
    )?;
    if !proportional {
        return Ok(());
    }
    let (work, _) = work_names(engine);
    let per_work = |repetition: &Repetition| -> Result<f64, String> {
        let cpu = repetition
            .server_cpu_seconds
            .ok_or_else(|| "server CPU is missing".to_owned())?;
        Ok(cpu / value(repetition, work)?)
    };
    let plain = per_work(plain)?;
    within(
        "spun server CPU per work",
        per_work(spun)?,
        plain * (1.0 - DRIFT),
        plain * (1.0 + DRIFT),
    )
}

/// The scraped repetition's server CPU beyond what its work costs at the
/// plain rate covers the known share of the scrape loop's round trips, and
/// its driver CPU grows by less than that.
fn scrape_is_server_cpu(
    engine: Engine,
    plain: &Repetition,
    scraped: &Repetition,
    scraping: f64,
) -> Result<(), String> {
    let (work, _) = work_names(engine);
    let extra = |cpu: fn(&Repetition) -> Option<f64>, what: &str| -> Result<f64, String> {
        let at = |repetition: &Repetition| {
            cpu(repetition).ok_or_else(|| format!("{what} CPU is missing"))
        };
        let per_work = at(plain)? / value(plain, work)?;
        Ok(at(scraped)? - per_work * value(scraped, work)?)
    };
    let server = extra(|repetition| repetition.server_cpu_seconds, "server")?;
    let driver = extra(|repetition| repetition.driver_cpu_seconds, "driver")?;
    within(
        "scrape server CPU",
        server,
        SCRAPE_FLOOR * scraping,
        f64::MAX,
    )?;
    within("scrape driver CPU", driver, f64::MIN, server)
}

/// Every check one engine's measured step keeps, over its three controlled
/// repetitions and the wrapper's observations of them. The server-CPU
/// controls compare windows at the plain window's CPU per unit of work, so
/// they run only where the server's CPU is `proportional` to its work.
fn step_holds(
    engine: Engine,
    proportional: bool,
    step: &StepRecord,
    observed: &[Observed],
) -> Result<(), String> {
    let at = |phase: Phase| {
        observed
            .iter()
            .find(|seen| seen.step == step.id && seen.phase == phase)
    };
    for (index, repetition) in step.repetitions.iter().enumerate() {
        let name = |error: String| format!("{} repetition {index}: {error}", step.id);
        window_matches(repetition).map_err(name)?;
        client_bounds_server(repetition).map_err(name)?;
        population_reconciles(engine, repetition).map_err(name)?;
        if repetition.reading("late_rows").is_present() {
            let phase = Phase::Repetition(u8::try_from(index).unwrap_or(u8::MAX));
            let inserted = at(phase)
                .and_then(|seen| seen.rows_inserted)
                .ok_or_else(|| name("no settled row counter was read".to_owned()))?;
            rows_match_the_server(repetition, inserted).map_err(name)?;
            let wire = repetition.reading("wire_bytes");
            if step.id.starts_with("native") {
                if wire.value.is_some() {
                    return Err(name("native writes report OTLP wire bytes".to_owned()));
                }
            } else {
                let wire = value(repetition, "wire_bytes").map_err(name)?;
                let retained = value(repetition, "retained_mib").map_err(name)? * MIB;
                if wire <= 0.0 || retained <= 0.0 || (wire - retained).abs() < 1.0 {
                    return Err(name(format!(
                        "wire bytes {wire} and retained Arrow bytes {retained} are not two sources"
                    )));
                }
            }
        }
    }
    if one_client(&step.id) {
        let [plain, spun, scraped] = step.repetitions.as_slice() else {
            return Err(format!("{}: three repetitions", step.id));
        };
        spin_is_driver_cpu(engine, proportional, plain, spun).map_err(|error| {
            let state = |repetition: &Repetition| {
                [
                    "published_files",
                    "memtable_backlog_mib",
                    "staged_backlog_mib",
                ]
                .map(|name| repetition.reading(name).value)
            };
            format!(
                "{}: {error} (server CPU {:?}, {:?}, {:?} s; published files, memtable and staged backlog MiB {:?}, {:?}, {:?})",
                step.id,
                plain.server_cpu_seconds,
                spun.server_cpu_seconds,
                scraped.server_cpu_seconds,
                state(plain),
                state(spun),
                state(scraped),
            )
        })?;
        let scraping = at(Phase::Repetition(2))
            .and_then(|seen| seen.scraping)
            .ok_or_else(|| format!("{}: the scrape loop did not run", step.id))?;
        if proportional {
            scrape_is_server_cpu(engine, plain, scraped, scraping)
                .map_err(|error| format!("{}: {error}", step.id))?;
        }
    }
    Ok(())
}

/// Each engine's every measured L1 case, through its real plan, server,
/// transport, instrumentation, resource window, conversion, and record,
/// keeps what independent references say: windows last the declared time,
/// the client's round trip bounds the server's time, every call is one
/// recorded server observation at each timing boundary, the server's
/// memtables accepted every acknowledged write row plus one audit row per
/// request, OTLP wire and retained Arrow bytes come from two
/// sources while native writes carry no wire bytes, a known driver spin is
/// driver CPU the server's does not absorb, and a known server scrape loop
/// is server CPU the driver's does not take, the server sides wherever its
/// CPU follows its window's own work. Wrong windows, processes,
/// cases, and boundaries substituted into the same checks trip them.
///
/// `RUSTFLAGS='-C force-frame-pointers=yes' CARGO_PROFILE_RELEASE_DEBUG=line-tables-only mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked --release --target-dir target/profiling -p wyrd-testing --bin capacity --run-ignored=only --no-capture -E 'test(=tests::pg_tests::engine_measurements_keep_boundaries_processes_and_windows)'`
/// after `mise run bench:build`, on a quiet host.
///
/// # Panics
///
/// Panics when a reading falls outside its reference or a substitution
/// passes a check.
#[tokio::test]
#[ignore = "needs the release server from `mise run bench:build`, the Postgres wrapper and a quiet host"]
async fn engine_measurements_keep_boundaries_processes_and_windows() {
    let directory = tempfile::tempdir().expect("directory");
    let runs = [
        (Engine::Bifrost, vec!["writes-parquet"]),
        (Engine::Bifrost, vec!["hot"]),
        (Engine::Bifrost, vec!["parquet"]),
        (Engine::Verification, vec![]),
        (Engine::Gateway, vec![]),
    ];
    let mut failures = Vec::new();
    let mut kept = Vec::new();
    for (engine, rest) in runs {
        let run = measured(engine, Level::One, &rest, directory.path()).await;
        // A writes-parquet window pays for the staging and publication it
        // causes, so its server CPU is not proportional to its own requests;
        // the read and other engines' runs prove server-process accounting.
        let proportional = run.record.experiment != "writes-parquet";
        // A derived step (a peak or scaling summary) measures no window of
        // its own; its measured inputs carry every check.
        for step in run
            .record
            .steps
            .iter()
            .filter(|step| step.status == Status::Measured)
        {
            match step_holds(engine, proportional, step, &run.observed) {
                Ok(()) => println!("{} {}: holds", run.record.experiment, step.id),
                Err(error) => failures.push(format!("{}: {error}", run.record.experiment)),
            }
            let timings = run
                .artifacts
                .join(format!("timings/{}/repetition-1.json.gz", step.id));
            if !timings.is_file() {
                let kept: Vec<_> = std::fs::read_dir(run.artifacts.join("timings"))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|entry| entry.file_name())
                    .collect();
                failures.push(format!("{} not kept; kept {kept:?}", timings.display()));
            }
        }
        kept.push((engine, run));
    }
    assert!(failures.is_empty(), "{failures:#?}");

    for (engine, run) in &kept {
        let steps = &run.record.steps;
        let one = steps
            .iter()
            .find(|step| one_client(&step.id))
            .expect("a one-client case");
        let [plain, spun, _] = one.repetitions.as_slice() else {
            panic!("three repetitions");
        };
        let mut wrong = plain.clone();
        wrong.seconds *= 1e3;
        assert!(window_matches(&wrong).is_err(), "a window read in ms");
        let mut swapped = spun.clone();
        std::mem::swap(
            &mut swapped.driver_cpu_seconds,
            &mut swapped.server_cpu_seconds,
        );
        assert!(
            spin_is_driver_cpu(*engine, true, plain, &swapped).is_err(),
            "server and driver processes swapped"
        );
        let mut inner = plain.clone();
        let client = value(plain, "client_p50_ms").expect("client p50");
        inner.set(
            "client_p50_ms",
            wyrd_testing::experiment::Reading::exact(client / 1e3),
        );
        assert!(
            client_bounds_server(&inner).is_err(),
            "a boundary inside the server's"
        );
        let many = steps
            .iter()
            .filter(|step| step.status == Status::Measured && !one_client(&step.id))
            .find_map(|step| step.repetitions.first())
            .expect("a many-client case");
        let mut crossed = many.clone();
        crossed.reconciliation = plain.reconciliation.clone();
        assert!(
            population_reconciles(*engine, &crossed).is_err(),
            "another case's population"
        );
        let scraping = run
            .observed
            .iter()
            .find(|seen| seen.step == one.id && seen.phase == Phase::Repetition(2))
            .and_then(|seen| seen.scraping)
            .expect("scrape loop");
        assert!(
            scrape_is_server_cpu(*engine, plain, plain, scraping).is_err(),
            "a window without the scrape loop"
        );
    }
}

/// The L1 sweep smoke (REQ-002, REQ-003, REQ-005, REQ-007; AC-002): the
/// sweep path the category commands use runs a memtable and a published
/// Variant Bifrost read case, each as its own case process under its own
/// fresh PostgreSQL project, server, storage root and client state, through
/// setup, warmup, three short windows, drains, outstanding-work capture,
/// teardown and persistence, and the saved sweep regenerates its table with
/// each read's tier. A Bifrost write case runs to VALID in its own sweep. A
/// writes sweep proves a failed case with confirmed cleanup lets the next
/// case start, and a case whose resources cannot be confirmed as its own
/// stops every later launch while keeping their rows. A Gateway smoke
/// offered far more than it can serve counts every missed arrival as an
/// error, so integrity judgment makes both of its cases INVALID in the saved
/// sweep while each case's cleanup is confirmed and the next case runs. A
/// Verification smoke runs a Rust and a Python direct-verify case to VALID
/// with confirmed cleanup, and an unflooded Gateway case runs to VALID, so
/// every category's sweep path is proven VALID.
///
/// `mise run test:benchmark:l1` after `mise run bench:build` and
/// `mise run bench:build:sdks`, with Docker.
///
/// # Panics
///
/// Panics when state is shared, cleanup evidence is missing, or a case
/// launches after cleanup could not be confirmed.
#[tokio::test]
#[ignore = "needs the release server and driver from `mise run bench:build` and Docker"]
async fn l1_sweeps_isolate_and_record_cases() {
    use crate::cases::{Category, Request, resolve};
    use crate::summary::{self, CaseStatus};
    use crate::sweep::Sweep;
    use wyrd_testing::experiment::Role;

    let root = repository();
    let program = wyrd_testing::capacity::release_binary()
        .expect("the release server from `mise run bench:build`")
        .with_file_name("capacity");
    assert!(
        program.exists(),
        "the release driver from `mise run bench:build`"
    );
    let sweep_in = |category: Category, rest: &[&str]| {
        let arguments = line(rest);
        let Ok(Request::Sweep(selection)) = resolve(category, &arguments) else {
            panic!("a sweep");
        };
        let mut sweep = Sweep::new(selection, &arguments, &root, true);
        sweep.program.clone_from(&program);
        sweep
    };
    let sweep_of = |rest: &[&str]| sweep_in(Category::BifrostWrites, rest);
    let cases = |sweep: &Sweep| {
        sweep
            .cases
            .iter()
            .enumerate()
            .map(|(index, case)| {
                summary::read_case(
                    &sweep
                        .directory
                        .join(format!("{}.json", Sweep::name(index + 1, case))),
                )
            })
            .collect::<Vec<_>>()
    };
    let docker = |args: &[&str]| {
        let output = std::process::Command::new("docker")
            .args(args)
            .output()
            .expect("docker");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    let project_has = |kind: &str, project: &str| {
        let label = format!("label=com.docker.compose.project={project}");
        let listed = match kind {
            "container" => docker(&["ps", "--all", "--quiet", "--filter", &label]),
            other => docker(&[other, "ls", "--quiet", "--filter", &label]),
        };
        !listed.is_empty()
    };

    let isolated = sweep_in(
        Category::BifrostReads,
        &[
            "--cases",
            "point-memtable-c1,span-shredded-c1",
            "--allow-dirty",
        ],
    );
    let interrupt = CancellationToken::new();
    let record = isolated
        .supervise(&interrupt, |case, n| {
            let sweep = &isolated;
            let interrupt = &interrupt;
            async move { sweep.attempt(case, n, interrupt).await }
        })
        .await;
    let attempted: Vec<summary::CaseRecord> = cases(&isolated)
        .into_iter()
        .map(|case| case.expect("a kept case record"))
        .collect();
    assert_eq!(attempted.len(), 2);
    for (entry, case) in record.cases.iter().zip(&attempted) {
        assert_eq!(
            entry.status,
            CaseStatus::Valid,
            "{}: {:?}",
            entry.selector,
            case.reasons
        );
        assert!(
            case.cleanup.confirmed
                && case.cleanup.surviving.is_empty()
                && case.cleanup.preexisting.is_empty(),
            "{:?}",
            case.cleanup
        );
        assert!(
            !std::path::Path::new(&case.cleanup.storage_root).exists(),
            "storage disposed"
        );
        for kind in ["container", "volume", "network"] {
            assert!(
                !project_has(kind, &case.cleanup.project),
                "{kind} of {}",
                case.cleanup.project
            );
        }
        let engine = case.record.as_ref().expect("engine record");
        let lifecycle = engine.lifecycle.as_ref().expect("lifecycle");
        assert_eq!(lifecycle.windows.len(), 4, "a warmup and three windows");
        assert!(lifecycle.setup_seconds > 0.0 && lifecycle.teardown_seconds > 0.0);
        assert!(
            lifecycle.owned.iter().all(|owned| !owned.alive()),
            "every owned process was reaped"
        );
        for role in [Role::Server, Role::Driver] {
            assert!(lifecycle.owned.iter().any(|owned| owned.role == role));
        }
        let outstanding = lifecycle
            .outstanding
            .as_ref()
            .expect("outstanding work before teardown");
        for key in [
            "memtable_bytes",
            "staged_members",
            "outstanding_claims",
            "outbox_pending",
        ] {
            assert!(outstanding.get(key).is_some(), "{key}: {outstanding}");
        }
        assert_eq!(engine.steps.len(), 1, "exactly its own case");
        assert!(engine.steps[0].aggregate.is_some());
    }
    let [first, second] = attempted.as_slice() else {
        panic!("two cases");
    };
    let identity = |case: &summary::CaseRecord| {
        let owned: Vec<String> = case
            .record
            .as_ref()
            .and_then(|record| record.lifecycle.as_ref())
            .map(|lifecycle| {
                lifecycle
                    .owned
                    .iter()
                    .map(|owned| format!("{}:{:?}", owned.pid, owned.started_unix))
                    .collect()
            })
            .unwrap_or_default();
        (
            case.cleanup.project.clone(),
            case.cleanup.storage_root.clone(),
            owned,
        )
    };
    let (one, two) = (identity(first), identity(second));
    assert_ne!(one.0, two.0, "distinct PostgreSQL projects");
    assert_ne!(one.1, two.1, "distinct storage roots");
    assert!(
        one.2.iter().all(|process| !two.2.contains(process)),
        "distinct processes: {one:?} / {two:?}"
    );
    let path = isolated.directory.join(summary::SWEEP_FILE);
    let table = summary::report(&path).expect("reads").expect("a sweep");
    assert!(
        table.contains("| point-memtable-c1 | memtable | VALID |")
            && table.contains("| span-shredded-c1 | published | VALID |"),
        "{table}"
    );
    assert!(table.contains("Mode: smoke"));
    for (index, case) in isolated.cases.iter().enumerate() {
        let _ = std::fs::remove_dir_all(isolated.directory.join(Sweep::name(index + 1, case)));
    }
    assert_eq!(
        summary::report(&path).expect("reads").expect("a sweep"),
        table,
        "regenerated without artifacts"
    );

    let written = sweep_of(&[
        "--cases",
        "native-write-c1,otlp-logs-skewed-c1,native-write-tables-c1",
        "--allow-dirty",
    ]);
    let record = written
        .supervise(&interrupt, |case, n| {
            let sweep = &written;
            let interrupt = &interrupt;
            async move { sweep.attempt(case, n, interrupt).await }
        })
        .await;
    for (entry, case) in record.cases.iter().zip(cases(&written)) {
        let case = case.expect("a kept case record");
        assert_eq!(
            entry.status,
            CaseStatus::Valid,
            "{}: {:?}",
            entry.selector,
            case.reasons
        );
        let engine = case.record.as_ref().expect("engine record");
        for window in &engine.steps[0].repetitions {
            let flushes = window.reading("flushes").value;
            let members = window.reading("flush_members").value;
            assert!(
                flushes.is_some() && members >= flushes,
                "{}: flushes {flushes:?}, members {members:?}",
                entry.selector
            );
            let by_trigger: Vec<Option<f64>> = [
                "flushes_age",
                "flushes_size",
                "flushes_pressure",
                "flushes_wal_cap",
            ]
            .map(|metric| window.reading(metric).value)
            .to_vec();
            assert!(
                by_trigger.iter().all(Option::is_some)
                    && by_trigger.iter().flatten().sum::<f64>() <= flushes.unwrap_or_default(),
                "{}: {by_trigger:?} of {flushes:?}",
                entry.selector
            );
        }
    }
    let table = summary::report(&written.directory.join(summary::SWEEP_FILE))
        .expect("reads")
        .expect("a sweep");
    assert!(
        table.starts_with("L1 bifrost-writes sweep\n")
            && table.contains("| native-write-c1 | VALID |")
            && table.contains("| otlp-logs-skewed-c1 | VALID |")
            && table.contains("| native-write-tables-c1 | VALID |"),
        "{table}"
    );

    let verified = sweep_in(
        Category::Verification,
        &[
            "--cases",
            "direct-verify-c1,direct-verify-python-r3000",
            "--allow-dirty",
        ],
    );
    let record = verified
        .supervise(&interrupt, |case, n| {
            let sweep = &verified;
            let interrupt = &interrupt;
            async move { sweep.attempt(case, n, interrupt).await }
        })
        .await;
    for (entry, case) in record.cases.iter().zip(cases(&verified)) {
        let case = case.expect("a kept case record");
        assert_eq!(
            entry.status,
            CaseStatus::Valid,
            "{}: {:?}",
            entry.selector,
            case.reasons
        );
        assert!(case.cleanup.confirmed, "{:?}", case.cleanup);
    }
    let table = summary::report(&verified.directory.join(summary::SWEEP_FILE))
        .expect("reads")
        .expect("a sweep");
    assert!(
        table.contains("| direct-verify-c1 | VALID |")
            && table.contains("| direct-verify-python-r3000 | VALID |"),
        "{table}"
    );

    let served = sweep_in(
        Category::Gateway,
        &[
            "--cases",
            "buffered-1kib-capture-metadata.c1",
            "--allow-dirty",
        ],
    );
    let record = served
        .supervise(&interrupt, |case, n| {
            let sweep = &served;
            let interrupt = &interrupt;
            async move { sweep.attempt(case, n, interrupt).await }
        })
        .await;
    let case = cases(&served).remove(0).expect("a kept case record");
    assert_eq!(
        record.cases[0].status,
        CaseStatus::Valid,
        "{:?}",
        case.reasons
    );
    assert!(case.cleanup.confirmed, "{:?}", case.cleanup);

    let flooded = sweep_in(
        Category::Gateway,
        &[
            "--cases",
            "buffered-1kib-capture-metadata.c1,streamed-1kib-capture-metadata.c1",
            "--pace",
            "1000000",
            "--allow-dirty",
        ],
    );
    let record = flooded
        .supervise(&interrupt, |case, n| {
            let sweep = &flooded;
            let interrupt = &interrupt;
            async move { sweep.attempt(case, n, interrupt).await }
        })
        .await;
    for (entry, case) in record.cases.iter().zip(cases(&flooded)) {
        let case = case.expect("a kept case record");
        assert_eq!(
            entry.status,
            CaseStatus::Invalid,
            "{}: {:?}",
            entry.selector,
            case.reasons
        );
        let engine = case.record.as_ref().expect("engine record");
        assert!(
            engine
                .reasons
                .iter()
                .any(|reason| reason.criterion.as_deref() == Some("no-errors")),
            "{}: {:?}",
            entry.selector,
            engine.reasons
        );
        assert!(case.cleanup.confirmed, "{:?}", case.cleanup);
    }
    let table = summary::report(&flooded.directory.join(summary::SWEEP_FILE))
        .expect("reads")
        .expect("a sweep");
    assert!(
        table.contains("| buffered-1kib-capture-metadata.c1 | INVALID: ")
            && table.contains("| streamed-1kib-capture-metadata.c1 | INVALID: "),
        "{table}"
    );

    let mut failing = sweep_of(&[
        "--cases",
        "otlp-logs-c1,otlp-spans-c1,otlp-spans-1k-c1,native-write-c64",
        "--allow-dirty",
    ]);
    failing
        .forwarded
        .extend(["--pace".to_owned(), "1".to_owned()]);
    let planted = format!("wyrd-l1-planted-{}", failing.stamp);
    docker(&[
        "volume",
        "create",
        "--label",
        &format!("com.docker.compose.project=wyrd-l1-{}-3", failing.stamp),
        &planted,
    ]);
    let launched = Arc::new(Mutex::new(Vec::new()));
    let record = failing
        .supervise(&interrupt, |case, n| {
            let sweep = &failing;
            let interrupt = &interrupt;
            let launched = Arc::clone(&launched);
            async move {
                launched
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(case.id);
                sweep.attempt(case, n, interrupt).await
            }
        })
        .await;
    docker(&["volume", "rm", &planted]);
    assert_eq!(
        record
            .cases
            .iter()
            .map(|entry| entry.status)
            .collect::<Vec<_>>(),
        [
            CaseStatus::Invalid,
            CaseStatus::Invalid,
            CaseStatus::Invalid,
            CaseStatus::NotRun
        ]
    );
    assert_eq!(
        *launched.lock().unwrap_or_else(PoisonError::into_inner),
        ["otlp-logs-c1", "otlp-spans-c1", "otlp-spans-1k-c1"]
    );
    let kept = cases(&failing);
    for case in &kept[..2] {
        let case = case.as_ref().expect("kept");
        assert!(case.cleanup.confirmed, "{:?}", case.cleanup);
        assert!(
            case.reasons
                .iter()
                .any(|reason| reason.contains("kept no engine record")),
            "{:?}",
            case.reasons
        );
        for kind in ["container", "volume", "network"] {
            assert!(!project_has(kind, &case.cleanup.project), "{kind}");
        }
    }
    let unowned = kept[2].as_ref().expect("kept");
    assert!(!unowned.cleanup.confirmed);
    assert!(
        unowned
            .cleanup
            .preexisting
            .iter()
            .any(|item| item.contains("volume")),
        "{:?}",
        unowned.cleanup
    );
    assert!(
        record.cases[3].reasons[0].contains("cleanup of `otlp-spans-1k-c1` could not be confirmed")
    );
    let table = summary::report(&failing.directory.join(summary::SWEEP_FILE))
        .expect("reads")
        .expect("a sweep");
    assert!(
        table.contains("| native-write-c64 | NOT RUN: not started: cleanup of `otlp-spans-1k-c1`"),
        "{table}"
    );
}
