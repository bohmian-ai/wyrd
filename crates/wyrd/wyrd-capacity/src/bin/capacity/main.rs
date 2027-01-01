//! Wyrd's opt-in benchmark experiments, run through `mise`:
//!
//! - `l1 <verification|gateway|bifrost>`: the category's L1 sweep, through
//!   `mise run benchmark:l1:<category>` ([`sweep`]): the routine cases in
//!   declared order, or exactly `--cases a,b` in that order, each its own
//!   process with fresh server, PostgreSQL, storage and clients on the case
//!   clock, ending with the category table; `--list-cases` lists every
//!   selector ([`cases`]) and runs nothing. `case ...` is the per-case
//!   process the sweep starts.
//! - `l2 <engine>`: competing open-loop work through capacity, overload, and
//!   recovery, through `mise run bench:l2:<engine>`.
//! - `report <record.json>`: regenerates a sweep's table from its saved
//!   sweep record, a case's full report from its case record, or an earlier
//!   experiment record's report.
//! - `profile <cpu-capture.json.gz> [thread-name]`: lists the functions each
//!   sampled thread group of a CPU capture spends its samples in, from its
//!   Samply symbol sidecar.
//! - `results`: writes every recorded run of `benchmarks/history/` into one HTML
//!   page at `target/benchmarks/results.html`, through
//!   `mise run bench:results`.
//!
//! Every experiment shares one runner (`wyrd_capacity::experiment`): a sealed
//! declaration, quiet-host checks, warmup and three windows, judgment, a
//! record, and exit 0 (VALID) or 2 (INVALID); a missed performance target is
//! reported and never changes the exit. An L1 case runs on the case clock
//! with its phase allowances and keeps its case record under
//! `target/benchmarks/l1/<category>/<sweep>/`; an L2 experiment appends a
//! schema-3 record under `benchmarks/history/<engine>/<experiment>/` (a
//! `--steps`, `--profile`, or `--allow-dirty` run's under
//! `target/benchmarks/`). `--profile [cpu|heap|both]` adds optional CPU
//! captures and heap profiles of both the server and this driver (bare
//! `--profile` is `both`), and `--allow-dirty` records a dirty source. L2
//! `--smoke` runs the same plan at smoke scale under
//! `target/benchmarks/smoke/`; the L1 smoke is the harness test lane's.

mod cases;
mod clickbench;
mod clickbench_compare;
mod client_queue;
mod flags;
mod gateway;
mod levels;
mod query;
mod readback;
mod summary;
mod sweep;
mod verification;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use wyrd_capacity::experiment::{DRIVER_CORES, Engine, Level};

use crate::levels::{Context, Plan};

/// The driver's allocator: the system allocator, reporting each allocation
/// and free to the heap sampler, which ignores them until `--profile heap`
/// or `both` starts it, so the driver's heap profiles follow the server's
/// sampling contract.
#[global_allocator]
static GLOBAL: wyrd_benchmark::heap::SampledSystem = wyrd_benchmark::heap::SampledSystem;

/// Where `results` writes the results page, under the repository root.
const RESULTS: &str = "target/benchmarks/results.html";

/// Dispatches the level command the arguments name.
///
/// The driver's runtime has one worker per core of its declared
/// [`DRIVER_CORES`] budget rather than one per host CPU, so the budget every
/// run is judged against is also the parallelism the driver schedules over.
fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().collect();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(usize::from(DRIVER_CORES))
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("capacity: cannot start the Tokio runtime: {error}");
            return ExitCode::from(2);
        }
    };
    if let Err(error) = wyrd_capacity::capacity::install_tracing() {
        eprintln!("capacity: cannot install the tracing registry: {error}");
        return ExitCode::from(2);
    }
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    ExitCode::from(runtime.block_on(Box::pin(dispatch(&arguments, &root))))
}

/// Runs the command in `arguments` (program name first) against the
/// repository at `root` and returns its exit code; a usage error exits 2
/// before any server starts.
async fn dispatch(arguments: &[String], root: &Path) -> u8 {
    let command = arguments.get(1).map(String::as_str);
    let engine = arguments.get(2).and_then(|name| engine(name));
    let rest = |skip: usize| -> Vec<String> {
        arguments
            .iter()
            .take(1)
            .chain(arguments.iter().skip(skip))
            .cloned()
            .collect()
    };
    let category = arguments
        .get(2)
        .and_then(|name| cases::Category::parse(name));
    match (command, engine) {
        (Some("l1"), _) if category.is_some() => match category {
            Some(category) => Box::pin(sweep::command(category, &rest(3), root)).await,
            None => 2,
        },
        (Some("case"), _) => Box::pin(sweep::case(arguments, root)).await,
        (Some("l2"), Some(engine)) => Box::pin(level(Level::Two, engine, &rest(3), root)).await,
        (Some("report"), _) if arguments.len() == 3 => {
            match levels::report(Path::new(&arguments[2])) {
                Ok(report) => {
                    println!("{report}");
                    0
                }
                Err(message) => {
                    eprintln!("capacity report: {message}");
                    2
                }
            }
        }
        (Some("report"), _) if arguments.len() > 3 => {
            let paths: Vec<&Path> = arguments[2..].iter().map(Path::new).collect();
            match verification::shared::report(&paths) {
                Ok(report) => {
                    print!("{report}");
                    0
                }
                Err(message) => {
                    eprintln!("capacity report: {message}");
                    2
                }
            }
        }
        (Some("compare"), _) => clickbench_compare::run_compare_cli(&arguments[2..]),
        (Some("profile"), _) if (3..=4).contains(&arguments.len()) => {
            let threads = arguments.get(3).map_or("", String::as_str);
            match levels::cpu_report(Path::new(&arguments[2]), threads) {
                Ok(report) => {
                    print!("{report}");
                    0
                }
                Err(message) => {
                    eprintln!("capacity profile: {message}");
                    2
                }
            }
        }
        (Some("clickbench"), _) => {
            if let Err(error) = start_benchmark() {
                eprintln!("capacity clickbench: {error}");
                return 2;
            }
            match clickbench::ClickBenchRunner::parse_args(&arguments[2..], root) {
                Ok(runner) => match runner.run().await {
                    Ok(code) => code,
                    Err(message) => {
                        eprintln!("capacity clickbench: {message}");
                        2
                    }
                },
                Err(message) => {
                    eprintln!("capacity clickbench: {message}");
                    2
                }
            }
        }
        (Some("results"), _) if arguments.len() == 2 => {
            let out = root.join(RESULTS);
            match levels::results(root, &out) {
                Ok(records) => {
                    println!("{records} records: {}", out.display());
                    0
                }
                Err(message) => {
                    eprintln!("capacity results: {message}");
                    2
                }
            }
        }
        _ => {
            eprintln!(
                "capacity: expected `l1 <verification|gateway|bifrost>`, `l2 <bifrost|verification|gateway>`, `report <record.json>`, `compare <before.json> <after.json>`, `compare --candidate <result.json> --control <control.json> --reference <ref.json> --stage <1|2|3>`, `profile <cpu-capture.json.gz> [thread-name]`, or `results`, got {:?}",
                &arguments[1.min(arguments.len())..]
            );
            2
        }
    }
}

/// The engine `name` selects.
fn engine(name: &str) -> Option<Engine> {
    levels::ENGINES
        .into_iter()
        .find(|engine| engine.name() == name)
}

/// Plans `engine` at `level` from `arguments` and runs it, as its smoke
/// under `--smoke`.
async fn level(level: Level, engine: Engine, arguments: &[String], root: &Path) -> u8 {
    if let Err(error) = start_benchmark() {
        eprintln!("capacity l{} {}: {error}", u8::from(level), engine.name());
        return 2;
    }
    let context = Context {
        level,
        arguments,
        root,
    };
    let planned = plan(engine, &context).and_then(|mut plan| {
        levels::select(&mut plan.declaration, arguments)?;
        Ok((plan, levels::profile(arguments)?))
    });
    match planned {
        Ok((mut plan, profile)) => {
            if context.smoke() {
                levels::smoke(&mut plan.declaration);
            }
            Box::pin(levels::execute(plan, root, profile)).await
        }
        Err(message) => {
            eprintln!("capacity l{} {}: {message}", u8::from(level), engine.name());
            2
        }
    }
}

/// Makes this driver process a benchmark recorder before it creates any
/// client, as `WYRD_METRICS_BENCHMARK_SNAPSHOT=1` makes its child server one,
/// so its own client, attempt, and fixture observations are kept; only
/// an L1 case process and `l2` start it, never `report` or `results`.
///
/// # Errors
///
/// Returns the refusal when another `metrics` recorder is already installed.
fn start_benchmark() -> Result<(), String> {
    wyrd_benchmark::install()
        .map_err(|error| format!("cannot start the benchmark recorder: {error}"))
}

/// The engine's plan at the context's level.
fn plan(engine: Engine, context: &Context<'_>) -> Result<Plan, String> {
    let base = levels::base(engine, context)?;
    match engine {
        Engine::Bifrost => query::plan(context, base),
        Engine::Verification => verification::plan(context, base),
        Engine::Gateway => gateway::plan(context, base),
    }
}

#[cfg(test)]
mod tests {
    mod loopback;
    pub mod pg_tests;

    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use wyrd_capacity::experiment::{
        Allowances, Arrivals, Declaration, Derive, Engine, ExperimentError, HostRecord, Level,
        Mode, Op, Options, Outcome, Over, Phase, Reading, Record, Repetition, Rule, Source, Status,
        Step, StepKind, Timing, Verdict, Workload, run,
    };
    use wyrd_capacity::profile::ProfileMode;
    use wyrd_capacity::release_server::{HostLoad, PEAK_SAMPLE_INTERVAL_MS};

    use loopback::{answered, serving};

    use super::dispatch;
    use crate::cases::{Category, Clock};
    use crate::levels::{self, Context};
    use crate::sweep;
    use crate::{gateway, query, verification};

    /// The host the test declarations measure on.
    pub(crate) const HOST: &str = "AMD Ryzen 9 9950X 16-Core Processor, 32 CPU / 91 GiB, linux";

    /// Another host, whose records never calibrate an L2 rate on [`HOST`].
    const OTHER_HOST: &str = "Apple M4 Max, 16 CPU / 64 GiB, macos";

    /// Adjusts a repetition the scripted workload returns.
    pub(crate) type Script = Box<dyn FnMut(&Step, Phase, &mut Repetition) + Send>;

    /// The repository root that holds `benchmarks/`.
    fn repository() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
    }

    /// A command line of `rest` after the program name.
    fn line(rest: &[&str]) -> Vec<String> {
        std::iter::once("capacity")
            .chain(rest.iter().copied())
            .map(str::to_owned)
            .collect()
    }

    /// `engine`'s real declaration at `level` from `rest` on the host
    /// `fingerprint`, over a clean source and a release build, reading
    /// `root`.
    ///
    /// # Panics
    ///
    /// Panics when the engine refuses the arguments.
    pub(crate) fn declare(
        engine: Engine,
        level: Level,
        rest: &[&str],
        fingerprint: &str,
        root: &Path,
    ) -> Declaration {
        let arguments = line(rest);
        let context = Context {
            level,
            arguments: &arguments,
            root,
        };
        let base = levels::assemble(
            engine,
            &context,
            Source::from_diff(
                "0123456789abcdef0123456789abcdef01234567".to_owned(),
                b"",
                false,
            ),
            json!({ "profile": "release", "rustflags": "-C force-frame-pointers=yes", "compiler": "rustc test" }),
            HostRecord {
                os: "linux".to_owned(),
                os_version: "test".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "test".to_owned(),
                logical_cpus: 32,
                memory_bytes: 1 << 36,
                storage: "file:// test store".to_owned(),
                fingerprint: fingerprint.to_owned(),
            },
            &[],
        );
        let mut declaration = match engine {
            Engine::Bifrost => query::declare(
                (level == Level::One).then(|| query::experiment(&arguments).expect("experiment")),
                &arguments,
                base,
                root,
            ),
            Engine::Verification => verification::declare(level, &arguments, base),
            Engine::Gateway => gateway::declare(level, &arguments, base, root),
        }
        .expect("engine declares");
        levels::select(&mut declaration, &arguments).expect("steps select");
        declaration
    }

    /// A repetition of `step` that meets every declared absolute limit, at
    /// its inclusive boundary where it has one: every raw metric reads 1
    /// over 2,000 samples, half a server core is used, and open-loop
    /// arrivals are all on time.
    fn passing(declaration: &Declaration, step: &Step, window: Duration) -> Repetition {
        let seconds = window.as_secs_f64();
        let mut repetition = Repetition {
            seconds,
            processes: vec!["wyrd-server".to_owned()],
            server_cpu_seconds: Some(seconds / 2.0),
            peak_memory_bytes: Some(1 << 30),
            memory_interval_ms: PEAK_SAMPLE_INTERVAL_MS,
            driver_cpu_seconds: Some(seconds / 10.0),
            arrivals: (declaration.level == Level::Two).then_some(Arrivals {
                scheduled: 10_000,
                sent: 10_000,
                completed: 10_000,
                missed: 0,
                capped: None,
                lateness_p99_us: Some(100.0),
            }),
            ..Repetition::default()
        };
        for metric in declaration
            .metrics
            .iter()
            .filter(|metric| metric.derive.is_none())
        {
            repetition.set(&metric.id, Reading::exact(1.0).with_samples(2_000));
        }
        for criterion in &declaration.criteria {
            let raw = declaration
                .metric(&criterion.metric)
                .is_some_and(|metric| metric.derive.is_none());
            let Rule { op, limit, .. } = criterion.rule;
            if raw && criterion.steps.contains(&step.id) {
                let value = match op {
                    Op::Lt => limit - 0.1,
                    Op::Gt => limit + 1.0,
                    Op::Le | Op::Ge => limit,
                };
                repetition.set(&criterion.metric, Reading::exact(value).with_samples(2_000));
            }
        }
        repetition
    }

    /// A workload that measures [`passing`] repetitions adjusted by its
    /// script, in paused time, and remembers every call.
    struct Scripted {
        /// The declaration measured.
        declaration: Declaration,
        /// The adjustment of each repetition.
        script: Script,
        /// Each call's step and phase.
        calls: Arc<Mutex<Vec<(String, Phase)>>>,
    }

    #[async_trait]
    impl Workload for Scripted {
        async fn prepare(&mut self) -> Result<(), ExperimentError> {
            Ok(())
        }

        fn processes(&self) -> Vec<u32> {
            Vec::new()
        }

        async fn measure(
            &mut self,
            step: &Step,
            phase: Phase,
            window: Duration,
        ) -> Result<Repetition, ExperimentError> {
            tokio::time::sleep(window).await;
            self.calls
                .lock()
                .expect("calls")
                .push((step.id.clone(), phase));
            let mut repetition = passing(&self.declaration, step, window);
            (self.script)(step, phase, &mut repetition);
            Ok(repetition)
        }

        async fn finish(&mut self) -> Result<(), ExperimentError> {
            Ok(())
        }
    }

    /// Runs `declaration` through the shared lifecycle on a quiet host with
    /// `script`, returning the record and the workload's calls.
    pub(crate) async fn execute(
        declaration: Declaration,
        script: Script,
    ) -> (Record, Vec<(String, Phase)>) {
        let calls = Arc::default();
        let mut workload = Scripted {
            declaration: declaration.clone(),
            script,
            calls: Arc::clone(&calls),
        };
        let artifacts = tempfile::tempdir().expect("artifacts");
        let options = Options {
            artifacts: artifacts.path().to_path_buf(),
            profile: None,
            interrupt: CancellationToken::new(),
            setup_spent: Duration::ZERO,
        };
        let quiet = |_| {
            std::future::ready(Some(HostLoad {
                logical_cpus: 32,
                seconds: 10.0,
                other_cores: 1.0,
                busiest: Vec::new(),
            }))
        };
        let record = run(declaration.seal(), &mut workload, quiet, &options).await;
        let calls = calls.lock().expect("calls").clone();
        (record, calls)
    }

    /// The outcome of criterion `id` on `step`, or `None` when it did not
    /// judge there.
    fn judged(record: &Record, step: &str, id: &str) -> Option<Outcome> {
        record
            .steps
            .iter()
            .find(|candidate| candidate.id == step)
            .and_then(|step| {
                step.criteria
                    .iter()
                    .find(|judgment| judgment.criterion == id)
            })
            .and_then(|judgment| judgment.outcome)
    }

    /// The outcome and run verdict a failing reading of criterion `id` of
    /// `declaration` gives: a median target is missed and the run stays
    /// VALID; an every-repetition criterion invalidates it.
    fn failing(declaration: &Declaration, id: &str) -> (Option<Outcome>, Verdict) {
        let criterion = declaration
            .criteria
            .iter()
            .find(|criterion| criterion.id == id)
            .expect("declared criterion");
        match criterion.rule.over {
            Over::Median | Over::Each => (Some(Outcome::Missed), Verdict::Valid),
            Over::Every => (Some(Outcome::Invalid), Verdict::Invalid),
        }
    }

    /// The steps criterion `id` of `declaration` applies to.
    fn applies(declaration: &Declaration, id: &str) -> Vec<String> {
        declaration
            .criteria
            .iter()
            .find(|criterion| criterion.id == id)
            .map(|criterion| criterion.steps.clone())
            .unwrap_or_default()
    }

    /// The measured and derived step ids of `declaration`.
    fn steps(declaration: &Declaration, measured: bool) -> Vec<String> {
        declaration
            .steps
            .iter()
            .filter(|step| (step.kind == StepKind::Measured) == measured)
            .map(|step| step.id.clone())
            .collect()
    }

    /// `prefix-c<clients>` for each client count.
    fn sweep(prefix: &str, separator: &str, clients: &[u64]) -> Vec<String> {
        clients
            .iter()
            .map(|clients| format!("{prefix}{separator}c{clients}"))
            .collect()
    }

    /// The Bifrost L1 script: rows per server CPU-second rise to a peak at
    /// 64 clients, native twice spans and spans twice logs, and every OTLP
    /// step sends 40 wire MiB per server CPU-second; the point lookup at 64
    /// clients reads `point_p99_ms`.
    fn bifrost_script(point_p99_ms: f64) -> Script {
        Box::new(move |step, _, repetition| {
            let cpu = repetition.server_cpu_seconds.expect("cpu");
            let curve = match step.number("clients") {
                Some(1) => 100_000.0,
                _ => 300_000.0,
            };
            let factor = match step.text("op") {
                Some("native-write") => 2.0,
                Some("otlp-spans" | "otlp-spans-1k") => 1.0,
                Some("otlp-logs") => 0.5,
                _ => {
                    if step.id == "point-c64" {
                        repetition.set("p99_ms", Reading::exact(point_p99_ms).with_samples(2_000));
                    }
                    return;
                }
            };
            repetition.set("rows", Reading::exact(curve * factor * cpu));
            if factor <= 1.0 {
                repetition.set("wire_bytes", Reading::exact(40.0 * 1_048_576.0 * cpu));
            }
        })
    }

    /// A case script: `work` reads `per_window` in every window, OTLP
    /// writes send `wire_mib` MiB, and every server and client percentile
    /// reads a histogram of 2,000 samples at `nanos`, kept for pooling.
    pub(crate) fn case_script(
        work: &'static str,
        per_window: f64,
        wire_mib: f64,
        nanos: u64,
    ) -> Script {
        Box::new(move |_, _, repetition| {
            repetition.set(work, Reading::exact(per_window));
            if wire_mib > 0.0 {
                repetition.set("wire_bytes", Reading::exact(wire_mib * 1_048_576.0));
            }
            let latencies =
                wyrd_benchmark::Distribution::of_durations(&vec![nanos; 2_000]).expect("durations");
            let ids: Vec<String> = repetition.metrics.keys().cloned().collect();
            for id in ids {
                let q = if id.ends_with("p99_ms") {
                    0.99
                } else if id.ends_with("p95_ms") {
                    0.95
                } else if id.ends_with("p50_ms") {
                    0.5
                } else {
                    continue;
                };
                repetition.set(&id, Reading::quantile(&latencies, q, 1e6));
            }
        })
    }

    /// The case record of `selector` in `category`, measured on the case
    /// clock through the shared runner with `script`.
    pub(crate) async fn case_record(
        category: Category,
        selector: &str,
        profile: Option<ProfileMode>,
        script: Script,
    ) -> crate::summary::CaseRecord {
        let case = category.case(selector).expect("registered");
        let arguments = crate::cases::Case::plan_arguments(&[case], &[]);
        let rest: Vec<&str> = arguments[1..].iter().map(String::as_str).collect();
        let mut declaration = declare(category.engine(), Level::One, &rest, HOST, &repository());
        sweep::narrow(
            &mut declaration,
            &[case.id],
            case.allowances(Clock::Full),
            false,
        )
        .expect("narrows");
        let (record, _) = execute(declaration, script).await;
        crate::summary::CaseRecord {
            protocol: crate::summary::CASE_PROTOCOL.to_owned(),
            protocol_version: crate::summary::PROTOCOL_VERSION,
            category: category.name().to_owned(),
            family: case.family.to_owned(),
            case: case.id.to_owned(),
            selector: case.selector(),
            mode: if profile.is_some() {
                crate::summary::SweepMode::Diagnostic
            } else {
                crate::summary::SweepMode::Standard
            },
            profile,
            started_at: record.started_at,
            verdict: record.verdict,
            reasons: record
                .reasons
                .iter()
                .map(|reason| reason.message.clone())
                .collect(),
            timings: std::collections::BTreeMap::new(),
            record: Some(record),
            cleanup: crate::summary::Cleanup {
                project: format!("wyrd-l1-test-{}", case.id),
                confirmed: true,
                ..crate::summary::Cleanup::default()
            },
        }
    }

    /// Runs `records` as the sweep `rest` of `category` under `root`, each
    /// launch returning the next record, and returns the sweep and its
    /// record.
    pub(crate) async fn saved_sweep(
        category: Category,
        rest: &[&str],
        root: &Path,
        records: Vec<crate::summary::CaseRecord>,
    ) -> (sweep::Sweep, crate::summary::SweepRecord) {
        let arguments = line(rest);
        let Ok(crate::cases::Request::Sweep(selection)) =
            crate::cases::resolve(category, &arguments)
        else {
            panic!("a sweep");
        };
        let sweep = sweep::Sweep::new(selection, &arguments, root, false);
        let pending = Arc::new(Mutex::new(std::collections::VecDeque::from(records)));
        let record = sweep
            .supervise(&CancellationToken::new(), |unit, _| {
                let pending = Arc::clone(&pending);
                async move {
                    let mut pending = pending.lock().expect("pending");
                    unit.iter()
                        .map(|_| pending.pop_front().expect("a record"))
                        .collect()
                }
            })
            .await;
        (sweep, record)
    }

    /// `script` plus the cold request and layout every `production` window
    /// carries: a 40 ms cold request, and 2 staged runs and no published
    /// object before, 1 published 8 MiB object and nothing staged after.
    fn as_loaded(mut script: Script) -> Script {
        Box::new(move |step, phase, repetition| {
            script(step, phase, repetition);
            repetition.set("cold_ms", Reading::exact(40.0));
            for (prefix, members, objects) in
                [("layout_before", 2.0, 0.0), ("layout_after", 0.0, 1.0)]
            {
                repetition.set(&format!("{prefix}.memtable_mib"), Reading::exact(4.0));
                repetition.set(&format!("{prefix}.staged_members"), Reading::exact(members));
                repetition.set(
                    &format!("{prefix}.staged_mib"),
                    Reading::exact(members * 3.0),
                );
                repetition.set(
                    &format!("{prefix}.published_objects"),
                    Reading::exact(objects),
                );
                repetition.set(
                    &format!("{prefix}.published_mib"),
                    Reading::exact(objects * 8.0),
                );
                repetition.set(
                    &format!("{prefix}.published_object_max_mib"),
                    if objects > 0.0 {
                        Reading::exact(8.0)
                    } else {
                        Reading::missing("no Parquet object is published")
                    },
                );
            }
        })
    }

    /// The `production` cases run as one unit after one load, yet each
    /// keeps its own row: tier `as loaded`, its cold request and its layout
    /// before and after. A lookup's scaling reading, printed when the sweep
    /// ran both of its cases, is the `c64` rate over 64 times the `c1` rate
    /// and names each case with its rate.
    ///
    /// # Panics
    ///
    /// Panics when a row, the cold or layout cell, or the reading is
    /// missing or names its rates as cases.
    #[tokio::test(start_paused = true)]
    async fn as_loaded_rows_and_derived_scaling_name_their_cases() {
        let root = tempfile::tempdir().expect("root");
        let records = vec![
            case_record(
                Category::BifrostReads,
                "production/point-c1",
                None,
                as_loaded(case_script("queries", 300.0, 0.0, 1_000_000)),
            )
            .await,
            case_record(
                Category::BifrostReads,
                "production/point-c64",
                None,
                as_loaded(case_script("queries", 9_600.0, 0.0, 1_000_000)),
            )
            .await,
        ];
        let (sweep, _) = saved_sweep(
            Category::BifrostReads,
            &["--cases", "production/point-c1,production/point-c64"],
            root.path(),
            records,
        )
        .await;
        let printed = crate::summary::report(&sweep.directory.join(crate::summary::SWEEP_FILE))
            .expect("reads")
            .expect("a sweep");
        let read_rows: Vec<&str> = printed
            .lines()
            .filter(|line| line.starts_with("| ") && !line.starts_with("| Case"))
            .collect();
        for (row, selector, record) in [
            (0, "production/point-c1", "01-production-point-c1.json"),
            (1, "production/point-c64", "02-production-point-c64.json"),
        ] {
            assert!(
                read_rows[row].starts_with(&format!("| {selector} | as loaded | VALID |")),
                "{}",
                read_rows[row]
            );
            assert!(
                read_rows[row].ends_with(&format!(
                    "| 40.000 ms | memtable 4.0 → 4.0 MiB; staged 2 → 0 members, 6.0 → 0.0 MiB; published 0 → 1 objects, 0.0 → 8.0 MiB, largest ? → 8.0 MiB | none | {record} |"
                )),
                "{}",
                read_rows[row]
            );
        }
        assert!(
            printed.contains(
                "- point-as-loaded-scaling: 0.500 (Q64 / (64 × Q1)) from `point-c64` (320.0 queries/s) and `point-c1` (10.0 queries/s)\n"
            ),
            "{printed}"
        );
    }

    /// Saved Bifrost writes and reads sweeps render the same tables again
    /// through `capacity report` after their temporary artifacts are
    /// removed: coverage, mode and path, rows in saved order with fixed
    /// units, each workload's headline (OTLP and native input, durable ACK
    /// p99, server query p99 and p95, client page p99), each read's storage
    /// tier, invalid and unstarted rows with their reasons and no
    /// performance cells, and derived readings only for selected inputs.
    /// Each case record still renders its full report, and neither the
    /// schema-3 comparison nor the L2 calibration reads it.
    ///
    /// # Panics
    ///
    /// Panics when a regenerated table or a report differs.
    #[tokio::test(start_paused = true)]
    async fn saved_sweeps_regenerate_their_summary_and_case_reports() {
        let root = tempfile::tempdir().expect("root");
        let writes = vec![
            case_record(
                Category::BifrostWrites,
                "otlp-logs-c64",
                None,
                case_script("rows", 60_000.0, 60.0, 2_000_000),
            )
            .await,
            case_record(
                Category::BifrostWrites,
                "native-write-c1",
                None,
                case_script("rows", 30_000.0, 0.0, 2_000_000),
            )
            .await,
        ];
        let (sweep, _) = saved_sweep(
            Category::BifrostWrites,
            &["--cases", "otlp-logs-c64,native-write-c1"],
            root.path(),
            writes,
        )
        .await;
        let path = sweep.directory.join(crate::summary::SWEEP_FILE);
        let printed = crate::summary::report(&path)
            .expect("reads")
            .expect("a sweep");
        std::fs::create_dir_all(
            sweep
                .directory
                .join("01-writes-parquet-otlp-logs-c64/profiles"),
        )
        .expect("artifacts");
        std::fs::remove_dir_all(sweep.directory.join("01-writes-parquet-otlp-logs-c64"))
            .expect("removed");
        assert_eq!(levels::report(&path).expect("regenerates"), printed);
        assert_eq!(
            dispatch(
                &line(&["report", path.to_str().expect("path")]),
                root.path()
            )
            .await,
            0
        );
        let lines: Vec<&str> = printed.lines().collect();
        assert_eq!(lines[0], "L1 bifrost-writes sweep");
        assert_eq!(lines[2], "Coverage: targeted selection of 2 cases");
        assert_eq!(lines[3], "Mode: standard");
        assert_eq!(lines[4], "Clock: full");
        assert_eq!(lines[5], format!("Sweep: {}", path.display()));
        assert_eq!(
            lines[7],
            "| Case | Status | Throughput | Server CPU per unit | Headline latency | Input | Target | Record |"
        );
        let rows = |printed: &str| -> Vec<String> {
            printed
                .lines()
                .filter(|line| line.starts_with("| ") && !line.starts_with("| Case"))
                .map(ToOwned::to_owned)
                .collect()
        };
        let written = rows(&printed);
        assert!(
            written[0].starts_with(
                "| otlp-logs-c64 | VALID | 1000.0 rows/s | 500.000 ms/1k rows | durable ACK p99: ("
            ),
            "{}",
            written[0]
        );
        assert!(written[0].contains(" ms, n=6000 | 1.00 MiB/s; 2.00 MiB/CPU-s | none | 01-writes-parquet-otlp-logs-c64.json |"), "{}", written[0]);
        assert!(
            written[1].starts_with(
                "| native-write-c1 | VALID | 500.0 rows/s | 1000.000 ms/1k rows | durable ACK p99: ("
            ),
            "{}",
            written[1]
        );
        assert!(
            written[1].contains("| unavailable: native input bytes are not measured |"),
            "{}",
            written[1]
        );
        assert!(
            !printed.contains("otlp-logs-peak") && !printed.contains("native-write-peak"),
            "a derived reading missing a selected input is not printed: {printed}"
        );
        for definition in [
            "\nDefinitions:\n",
            "- **Server CPU per unit**: CPU time (user and system) of the server process",
            "- **Headline latency**, *durable ACK p99*: per write request",
            "- **Input**: OTLP writes only",
        ] {
            assert!(printed.contains(definition), "{definition} in {printed}");
        }
        assert!(!printed.contains("Tier"), "writes have no tier: {printed}");

        let mut invalid = case_record(
            Category::BifrostReads,
            "parquet/point-c64",
            None,
            case_script("queries", 30_000.0, 0.0, 1_000_000),
        )
        .await;
        invalid.verdict = Verdict::Invalid;
        invalid.reasons = vec!["window 2: wrong | answer".to_owned()];
        invalid.cleanup.confirmed = false;
        let reads = vec![
            case_record(
                Category::BifrostReads,
                "parquet/full-scan-c1",
                None,
                case_script("queries", 300.0, 0.0, 40_000_000),
            )
            .await,
            case_record(
                Category::BifrostReads,
                "ui-sql/staged-ui-c8",
                None,
                case_script("requests", 600.0, 0.0, 9_000_000),
            )
            .await,
            invalid,
        ];
        let (read_sweep, record) = saved_sweep(
            Category::BifrostReads,
            &[
                "--cases",
                "parquet/full-scan-c1,ui-sql/staged-ui-c8,parquet/point-c64,parquet/point-c1",
            ],
            root.path(),
            reads,
        )
        .await;
        let read_path = read_sweep.directory.join(crate::summary::SWEEP_FILE);
        let printed_reads = levels::report(&read_path).expect("reads");
        assert!(
            printed_reads.starts_with("L1 bifrost-reads sweep\n"),
            "{printed_reads}"
        );
        assert!(
            printed_reads.contains(
                "\n| Case | Tier | Status | Throughput | Server CPU per unit | Headline latency | Cold request | Layout before → after | Target | Record |\n"
            ),
            "{printed_reads}"
        );
        let read_rows = rows(&printed_reads);
        assert!(
            read_rows[0].starts_with(
                "| parquet/full-scan-c1 | published | VALID | 10.0 queries/s | 50.000 ms/query | server query p95: ("
            ),
            "{}",
            read_rows[0]
        );
        assert!(
            read_rows[1].starts_with(
                "| ui-sql/staged-ui-c8 | staged | VALID | 20.0 pages/s | 25.000 ms/page | client page p99: ("
            ),
            "{}",
            read_rows[1]
        );
        assert_eq!(
            read_rows[2],
            "| parquet/point-c64 | published | INVALID: window 2: wrong \\| answer | — | — | — | — | — | — | 03-parquet-point-c64.json |",
        );
        assert_eq!(
            read_rows[3],
            "| parquet/point-c1 | published | NOT RUN: not started: cleanup of `parquet/point-c64` could not be confirmed within its teardown allowance | — | — | — | — | — | — | unavailable |"
        );
        assert!(
            printed_reads.contains(
                "- point-scaling: incomplete: `point-c1` is not VALID; `point-c64` is not VALID\n"
            ),
            "{printed_reads}"
        );
        assert!(
            !printed_reads.contains("span-trace-scaling"),
            "no input selected"
        );
        for definition in [
            "- **Tier**: where the queried rows live",
            "  - *server query p99*: per query, the server's time from the request's arrival at its outermost HTTP middleware",
            "  - *client page p99* (UI SQL)",
            "- **Variant reads**: both count, over the same published spans,",
            "Shown only when the sweep ran both cases.",
        ] {
            assert!(
                printed_reads.contains(definition),
                "{definition} in {printed_reads}"
            );
        }
        assert!(
            !printed_reads.contains("| Input |"),
            "reads have no input: {printed_reads}"
        );
        assert_eq!(record.exit_code(), 2);

        let case = crate::summary::read_case(
            &sweep.directory.join("01-writes-parquet-otlp-logs-c64.json"),
        )
        .expect("case");
        let full = levels::report(&sweep.directory.join("01-writes-parquet-otlp-logs-c64.json"))
            .expect("full report");
        assert!(full.starts_with("L1 case otlp-logs-c64 (bifrost-writes / writes-parquet), protocol wyrd-l1-case v1\nMode: standard\n"), "{full}");
        assert!(full.contains("| measurement | 180.0 | 180 |"), "{full}");
        assert!(full.contains("| repetition-3 | 60.000 | 0.000 |"), "{full}");
        assert!(
            full.contains(
                "Case aggregate: throughput 1000.0 rows/s; server CPU 500.000 ms/1k rows;"
            ),
            "{full}"
        );
        let engine = case.record.as_ref().expect("engine record");
        assert!(
            full.ends_with(&engine.render()),
            "the engine report follows"
        );
        assert!(
            Record::parse(
                &std::fs::read_to_string(
                    sweep.directory.join("01-writes-parquet-otlp-logs-c64.json")
                )
                .expect("text")
            )
            .is_err(),
            "a case record is never a schema-3 record"
        );

        let writes = declare(
            Engine::Bifrost,
            Level::One,
            &["writes-parquet"],
            HOST,
            &repository(),
        );
        let (mut legacy, _) = execute(writes, bifrost_script(4.9)).await;
        let base = declare(Engine::Bifrost, Level::Two, &[], HOST, root.path());
        assert!(
            query::calibrate(std::slice::from_ref(&legacy), &base).is_ok(),
            "a historical record calibrates"
        );
        assert!(legacy.compare(&legacy).is_ok());
        let old = root.path().join("legacy.json");
        std::fs::write(&old, serde_json::to_vec(&legacy).expect("json")).expect("saved");
        assert!(
            levels::compare(&path, &old)
                .expect_err("one L1 record")
                .contains("earlier experiment record")
        );
        let earlier = legacy.clone();
        legacy.lifecycle.clone_from(&engine.lifecycle);
        assert!(
            query::calibrate(std::slice::from_ref(&legacy), &base).is_err(),
            "a case-protocol record never calibrates"
        );
        assert!(earlier.compare(&legacy).is_err());
    }

    /// Previous performance targets apply in neither ordinary nor profiled
    /// sweeps: a case whose pooled p99 would miss the old overhead target
    /// keeps that target inapplicable in both, its row's Target cell names
    /// only the current goal it misses, and the profiled sweep marks its mode and every VALID row
    /// diagnostic while its case report keeps the profile's capture notes.
    ///
    /// # Panics
    ///
    /// Panics when a previous target is judged or profiling loses evidence.
    #[tokio::test(start_paused = true)]
    async fn profiled_sweeps_apply_no_previous_targets_and_keep_capture_evidence() {
        let root = tempfile::tempdir().expect("root");
        let mut profiled = case_record(
            Category::Verification,
            "direct-verify-c64",
            Some(ProfileMode::Cpu),
            case_script("verifications", 3_000.0, 0.0, 900_000),
        )
        .await;
        let plain = case_record(
            Category::Verification,
            "direct-verify-c64",
            None,
            case_script("verifications", 3_000.0, 0.0, 900_000),
        )
        .await;
        if let Some(record) = profiled.record.as_mut() {
            record.artifacts.profile.requested = true;
            record.artifacts.profile.mode = Some(ProfileMode::Cpu);
            record.artifacts.profile.notes =
                vec!["samply was not found: no CPU capture".to_owned()];
        }
        let (sweep, _) = saved_sweep(
            Category::Verification,
            &["--cases", "direct-verify-c64", "--profile", "cpu"],
            root.path(),
            vec![profiled],
        )
        .await;
        let printed = crate::summary::report(&sweep.directory.join(crate::summary::SWEEP_FILE))
            .expect("reads")
            .expect("a sweep");
        assert!(
            printed.contains("Mode: diagnostic (profile cpu; readings are diagnostic)\n"),
            "{printed}"
        );
        let row = printed
            .lines()
            .find(|line| line.starts_with("| direct-verify-c64"))
            .expect("row");
        assert!(
            printed.contains("| Case | Status | Throughput | Server CPU per unit | Server overhead p99 | Client round trip p99 | Target | Record |\n"),
            "{printed}"
        );
        assert!(row.starts_with("| direct-verify-c64 | VALID (diagnostic) | 100.0 verifications/s | 5.000 ms/verification | ("), "{row}");
        assert_eq!(
            row.matches("ms, n=6000 |").count(),
            2,
            "server overhead and client round trip each have a column: {row}"
        );
        assert!(
            printed.contains(
                "- **Client round trip p99**: per direct verification, the caller's time"
            ),
            "{printed}"
        );
        assert!(
            row.ends_with(
                "| agent-overhead-p99: missed | 01-direct-verify-direct-verify-c64.json |"
            ),
            "{row}"
        );
        let target = |record: &crate::summary::CaseRecord| {
            record.record.as_ref().expect("record").steps[0]
                .criteria
                .iter()
                .filter(|judgment| judgment.criterion == "overhead-p99")
                .map(|judgment| {
                    (
                        judgment.criterion.clone(),
                        judgment.outcome,
                        judgment.applicable,
                    )
                })
                .collect::<Vec<_>>()
        };
        let case = crate::summary::read_case(
            &sweep
                .directory
                .join("01-direct-verify-direct-verify-c64.json"),
        )
        .expect("case");
        assert_eq!(target(&case), target(&plain));
        assert!(
            !target(&case).is_empty(),
            "direct-verify-c64 still reads its overhead aggregate"
        );
        assert!(
            target(&case)
                .iter()
                .all(|(_, outcome, applicable)| outcome.is_none() && !applicable),
            "{:?}",
            target(&case)
        );
        assert_eq!(plain.verdict, wyrd_capacity::experiment::Verdict::Valid);
        let full = crate::summary::render_case(&case);
        assert!(
            full.contains("Mode: diagnostic (profile cpu; readings are diagnostic)\n"),
            "{full}"
        );
        assert!(
            full.contains("- note: samply was not found: no CPU capture\n"),
            "{full}"
        );
    }

    /// Through the command line, `--list-cases` lists every category and
    /// exits 0, and a bad selector, flag or profile mode exits 2, both
    /// before any release build is read or sweep directory created; the
    /// earlier per-engine L1 commands no longer exist.
    ///
    /// # Panics
    ///
    /// Panics when listing or refusal starts work.
    #[tokio::test]
    async fn category_commands_list_and_refuse_before_launch() {
        let root = tempfile::tempdir().expect("root");
        for category in ["verification", "gateway", "bifrost-writes", "bifrost-reads"] {
            assert_eq!(
                dispatch(&line(&["l1", category, "--list-cases"]), root.path()).await,
                0
            );
        }
        for refused in [
            &["l1", "bifrost-reads", "--cases", "memtable-ui-c8"][..],
            &["l1", "bifrost-reads", "--cases", "otlp-logs-c1"],
            &["l1", "bifrost", "--list-cases"],
            &["l1", "gateway", "--cases", "point-c1"],
            &["l1", "verification", "--steps", "direct-verify-c1"],
            &["l1", "verification", "--profile", "wall"],
            &["l1", "verification", "--smoke"],
            &["l1"],
            &["l1", "bifrost-writes", "writes-parquet"],
        ] {
            assert_eq!(
                dispatch(&line(refused), root.path()).await,
                2,
                "{refused:?}"
            );
        }
        assert!(
            !root.path().join("target").exists(),
            "no sweep directory was created"
        );
    }

    /// Each category's `benchmark:l1:<category> -- --list-cases` script
    /// lists from the registry without a prepared driver and without
    /// building: in a checkout holding only the script and the registry,
    /// with `cargo` and `mise` replaced by stubs that record any call, it
    /// prints exactly the driver's listing, and a bad category, flag or
    /// selector is refused; neither calls a stub. An accepted command line
    /// makes the one optimized build and, once each, only the engine and SDK
    /// builds its selected cases run.
    ///
    /// # Panics
    ///
    /// Panics when a listing differs, a build tool is called for a refused
    /// command line, or an accepted one prepares anything else.
    #[test]
    fn category_listing_scripts_build_nothing() {
        use std::os::unix::fs::PermissionsExt as _;
        let checkout = tempfile::tempdir().expect("checkout");
        for path in [
            "scripts/benchmarks/l1.sh",
            "crates/wyrd/wyrd-capacity/src/bin/capacity/cases.tsv",
        ] {
            let target = checkout.path().join(path);
            std::fs::create_dir_all(target.parent().expect("parent")).expect("directory");
            std::fs::copy(repository().join(path), &target).expect("copied");
        }
        let stubs = tempfile::tempdir().expect("stubs");
        let calls = stubs.path().join("calls");
        for tool in ["cargo", "mise"] {
            let stub = stubs.path().join(tool);
            std::fs::write(
                &stub,
                format!(
                    "#!/bin/sh\necho {tool} \"$@\" >> '{}'\nexit 1\n",
                    calls.display()
                ),
            )
            .expect("stub");
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))
                .expect("executable");
        }
        let path = format!("{}:/usr/bin:/bin", stubs.path().display());
        let script = checkout.path().join("scripts/benchmarks/l1.sh");
        let listing = |arguments: &[&str]| {
            std::process::Command::new("/bin/bash")
                .arg(&script)
                .args(arguments)
                .env("PATH", &path)
                .output()
                .expect("the script runs")
        };
        for category in Category::ALL {
            let listed = listing(&[category.name(), "--list-cases"]);
            assert!(
                listed.status.success(),
                "{}",
                String::from_utf8_lossy(&listed.stderr)
            );
            assert_eq!(String::from_utf8_lossy(&listed.stdout), category.list());
        }
        let refused = listing(&["bifrost-reads", "--list-cases", "--cases", "point-c1"]);
        assert_eq!(refused.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("takes no other flag"),
            "{}",
            String::from_utf8_lossy(&refused.stderr)
        );
        for (arguments, named) in [
            (&["gateways"][..], "not a category"),
            (&["gateway", "--cases", "point-c1"], "`point-c1`"),
            (&["gateway", "--cases", ""], "needs a value"),
            (&["bifrost-reads", "--cases", "point-c1"], "ambiguous"),
            (
                &[
                    "bifrost-reads",
                    "--cases",
                    "full-scan-c1,production/full-scan-c1",
                ],
                "full-scan-c1`",
            ),
            (
                &[
                    "verification",
                    "--cases",
                    "direct-verify-c1,direct-verify-c1",
                ],
                "more than once",
            ),
            (
                &["verification", "--soak", "--cases", "engine-verify-c2"],
                "`engine-verify-c2`",
            ),
            (&["bifrost-writes", "--soak"], "--soak"),
            (&["verification", "--pace", "10"], "--pace"),
            (&["gateway", "--profile", "wall"], "wall"),
            (&["gateway", "--steps", "x"], "--steps"),
        ] {
            let refused = listing(arguments);
            assert_eq!(refused.status.code(), Some(2), "{arguments:?}");
            let said = String::from_utf8_lossy(&refused.stderr).into_owned();
            assert!(said.contains(named), "{arguments:?}: {said}");
        }
        assert!(
            !calls.exists(),
            "a build tool was called: {}",
            std::fs::read_to_string(&calls).unwrap_or_default()
        );

        let logged =
            |name: &str| format!("#!/bin/sh\necho {name} \"$@\" >> '{}'\n", calls.display());
        std::fs::write(stubs.path().join("mise"), logged("mise")).expect("stub");
        let driver = checkout.path().join("target/profiling/dist/capacity");
        std::fs::create_dir_all(driver.parent().expect("parent")).expect("directory");
        std::fs::write(&driver, logged("capacity")).expect("driver");
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
        let (engine, python, typescript) = ("engine", "sdks:python", "sdks:typescript");
        for (command, builds) in [
            ("gateway", &[][..]),
            ("gateway --soak", &[]),
            (
                "gateway --cases streamed-1kib-capture-metadata.c1,buffered-1kib-capture-metadata.c64 --soak",
                &[],
            ),
            ("gateway --pace 50 --profile --allow-dirty", &[]),
            ("verification", &[engine, python, typescript]),
            ("verification --soak", &[engine, python, typescript]),
            (
                "verification --cases direct-verify-assert-r3000,queued-verify-assert-d64,mixed-verify-assert-r3000 --soak",
                &[],
            ),
            ("verification --profile both --cases queued-verify-d64", &[]),
            (
                "verification --cases engine-verify-c1,engine-verify-c64",
                &[engine],
            ),
            (
                "verification --cases direct-verify-python-r3000,direct-verify-assert-python-r3000 --profile cpu",
                &[python],
            ),
            (
                "verification --profile heap --cases direct-verify-r3000,direct-verify-typescript-c1",
                &[typescript],
            ),
        ] {
            let _ = std::fs::remove_file(&calls);
            let arguments: Vec<&str> = command.split(' ').collect();
            assert!(listing(&arguments).status.success(), "{command}");
            let builds: Vec<String> = builds
                .iter()
                .map(|build| format!("mise run bench:build:{build}\n"))
                .collect();
            let builds = builds.concat();
            assert_eq!(
                std::fs::read_to_string(&calls).expect("calls"),
                format!("mise run bench:build\n{builds}capacity l1 {command}\n")
            );
        }
    }

    /// Every registered L1 case is a measured step its engine declares when
    /// the case's own plan arguments select it; narrowing keeps exactly that
    /// step and the criteria judging it on the case clock, the declaration
    /// admits work, and the same case narrows to the same declaration
    /// however often it is resolved.
    ///
    /// # Panics
    ///
    /// Panics when a registered case is undeclared or narrows differently.
    #[test]
    fn registered_cases_narrow_to_their_engine_declarations() {
        let root = repository();
        for category in Category::ALL {
            for case in category.cases() {
                let narrowed = || {
                    let arguments = crate::cases::Case::plan_arguments(&[case], &[]);
                    let rest: Vec<&str> = arguments[1..].iter().map(String::as_str).collect();
                    let mut declaration =
                        declare(category.engine(), Level::One, &rest, HOST, &root);
                    sweep::narrow(
                        &mut declaration,
                        &[case.id],
                        case.allowances(Clock::Full),
                        false,
                    )
                    .expect("narrows");
                    if let Some(timing) = declaration.controls.get_mut("timing") {
                        timing["timer_resolution_ns"] = json!("measured on this host");
                    }
                    declaration
                };
                let declaration = narrowed();
                assert_eq!(
                    declaration
                        .steps
                        .iter()
                        .map(|step| step.id.as_str())
                        .collect::<Vec<_>>(),
                    [case.id],
                    "{}",
                    case.selector()
                );
                assert_eq!(declaration.experiment, case.family, "{}", case.selector());
                assert_eq!(
                    declaration.timing,
                    Level::case_timing(case.allowances(Clock::Full))
                );
                assert_eq!(declaration.selection, None);
                assert!(
                    declaration
                        .criteria
                        .iter()
                        .all(|criterion| criterion.steps == [case.id]),
                    "{}",
                    case.selector()
                );
                assert!(
                    declaration.refusals().is_empty(),
                    "{}: {:?}",
                    case.selector(),
                    declaration.refusals()
                );
                assert_eq!(declaration, narrowed(), "{}", case.selector());
            }
        }
        let mut undeclared = declare(Engine::Gateway, Level::One, &[], HOST, &root);
        assert!(sweep::narrow(&mut undeclared, &["point-c1"], Allowances::L1, false).is_err());
    }

    /// V10: each engine's default L1 declaration is complete, uses the
    /// shared L1 windows, applies fixed 64-client SLOs only at 64 clients,
    /// picks sanity-floor peaks from the measured sweep, and records a
    /// selected subset's omissions.
    ///
    /// # Panics
    ///
    /// Panics when a declaration or its judgment departs from the matrix.
    #[tokio::test(start_paused = true)]
    async fn level_one_declares_complete_engine_coverage() {
        let root = repository();
        let timing = Level::One.timing();
        assert_eq!(
            (
                timing.warmup_seconds,
                timing.repetition_seconds,
                timing.repetitions,
                timing.budget_seconds
            ),
            (5, 5, 3, 300)
        );

        let experiment = |experiment: query::Experiment, rest: &[&str], host: &str| {
            let rest: Vec<&str> = std::iter::once(experiment.name())
                .chain(rest.iter().copied())
                .collect();
            declare(Engine::Bifrost, Level::One, &rest, host, &root)
        };
        assert_eq!(
            query::Experiment::ALL
                .map(query::Experiment::name)
                .as_slice(),
            ["writes-parquet", "production", "hot", "parquet", "ui-sql"],
            "a complete Bifrost L1 suite is five records"
        );
        let ui = query::Experiment::parse("ui-sql")
            .map(|ui| experiment(ui, &[], HOST))
            .expect("ui-sql is an L1 experiment");
        assert!(ui.refusals().is_empty(), "{:?}", ui.refusals());
        for control in ["fixture", "limits", "workload", "corpus"] {
            assert!(ui.controls.contains_key(control), "ui-sql {control}");
        }
        assert_eq!(
            ui.controls["corpus"]["sha256"].as_str(),
            Some(query::ui::corpus_digest().as_str()),
            "a ui-sql record names the exact frozen SQL it ran"
        );
        let ui_steps: Vec<&str> = ui.steps.iter().map(|step| step.id.as_str()).collect();
        assert_eq!(
            ui_steps,
            [
                "memtable-ui-c1",
                "memtable-ui-c8",
                "staged-ui-c1",
                "staged-ui-c8",
                "published-ui-c1",
                "published-ui-c8"
            ],
            "one combined step per residence and client count"
        );
        assert_eq!(
            ui.timing, timing,
            "ui-sql keeps the standard L1 windows and budget"
        );
        let declared = |id: String| ui.metrics.iter().any(|metric| metric.id == id);
        for observation in [
            "page.traces",
            "page.metrics",
            "statement.trace-list",
            "statement.verify-chart-verdict",
            "statement.metrics-histogram",
        ] {
            for stat in ["count", "p95_us"] {
                let id = format!("diagnostic.driver.{observation}.{stat}");
                assert!(declared(id.clone()), "ui-sql declares {id}");
            }
        }
        assert!(
            !declared("diagnostic.driver.statement.span-detail.count".to_owned()),
            "standalone statements are checked for correctness, not timed"
        );
        for criterion in ["no-errors", "exact-answers", "p95-samples"] {
            assert!(
                ui.criteria.iter().any(|judged| judged.id == criterion),
                "ui-sql judges {criterion}"
            );
        }
        for (name, requests, layout) in [
            ("ui-sql-10x", 5_000, "canonical"),
            ("ui-sql-learned", 500, "learned"),
        ] {
            let extended = query::Experiment::parse(name).map_or_else(
                || panic!("{name} is an extended L1 experiment"),
                |extended| experiment(extended, &[], HOST),
            );
            assert!(
                !query::Experiment::ALL
                    .map(query::Experiment::name)
                    .contains(&name),
                "{name} runs only when selected"
            );
            assert!(extended.refusals().is_empty(), "{:?}", extended.refusals());
            assert_eq!(extended.experiment, name);
            assert_eq!(
                extended.controls["fixture"]["journey"]["requests"],
                requests
            );
            assert_eq!(extended.controls["fixture"]["layout"], layout);
            assert_eq!(
                extended
                    .steps
                    .iter()
                    .map(|step| step.id.as_str())
                    .collect::<Vec<_>>(),
                ui_steps,
                "{name} measures the same steps as ui-sql"
            );
            assert_eq!(
                extended.timing, timing,
                "{name} keeps the L1 windows and budget"
            );
        }
        assert_eq!(ui.controls["fixture"]["layout"], "canonical");
        assert_eq!(
            query::Experiment::parse("writes-hot"),
            None,
            "the retired hot-write experiment has no alias"
        );
        let writes = experiment(query::Experiment::WritesParquet, &[], HOST);
        let hot = experiment(query::Experiment::Hot, &[], HOST);
        let parquet = experiment(query::Experiment::Parquet, &[], HOST);
        for (bifrost, budget) in [(&writes, 480), (&hot, 300), (&parquet, 300)] {
            assert!(bifrost.refusals().is_empty(), "{:?}", bifrost.refusals());
            assert_eq!(
                bifrost.timing,
                Timing {
                    budget_seconds: budget,
                    ..timing
                },
                "writes-parquet fits 480 s and every other L1 experiment 300 s"
            );
            for control in ["fixture", "limits", "workload", "timing"] {
                assert!(bifrost.controls.contains_key(control), "{control}");
            }
            assert!(
                bifrost.controls["timing"]["timer_resolution_ns"]
                    .as_u64()
                    .is_some_and(|ns| ns > 0),
                "the measured timer resolution is a declared control"
            );
        }
        for metric in [
            "rows_per_s_per_vcpu",
            "rows_per_cpu_s",
            "stored_mib_per_s_per_vcpu",
            "stored_mib_per_cpu_s",
            "memory_per_mib_s",
            "published_files",
            "memtable_backlog_mib",
            "staged_backlog_mib",
        ] {
            assert!(writes.metric(metric).is_some(), "{metric}");
        }
        for metric in [
            "queries_per_s_per_vcpu",
            "queries_per_cpu_s",
            "span_shredding_faults",
            "storage_ratio.otlp-spans",
            "compression.otlp-spans",
            "compression.otlp-logs",
        ] {
            assert!(parquet.metric(metric).is_some(), "{metric}");
        }
        let mut measured = Vec::new();
        for op in query::WriteOp::ALL {
            measured.extend(sweep(op.name(), "-", &query::PAIR));
        }
        assert_eq!(steps(&writes, true), measured);
        assert_eq!(
            steps(&writes, false),
            [
                "otlp-spans-peak",
                "otlp-spans-1k-peak",
                "otlp-logs-peak",
                "otlp-logs-tenants-peak",
                "otlp-logs-skewed-peak",
                "native-write-peak",
                "native-write-tables-peak"
            ]
        );
        let windows = |declaration: &Declaration| -> Vec<(String, u64)> {
            declaration
                .steps
                .iter()
                .filter(|step| step.kind == StepKind::Measured)
                .map(|step| {
                    (
                        step.id.clone(),
                        declaration.step_timing(step).repetition_seconds,
                    )
                })
                .filter(|(_, seconds)| *seconds != timing.repetition_seconds)
                .collect()
        };
        assert_eq!(
            windows(&writes),
            [
                ("otlp-spans-c1".to_owned(), 10),
                ("otlp-spans-1k-c1".to_owned(), 10),
                ("native-write-c1".to_owned(), 10),
                ("native-write-c64".to_owned(), 10),
                ("native-write-tables-c1".to_owned(), 10),
                ("native-write-tables-c64".to_owned(), 10)
            ],
            "only steps a 5 s window leaves short of their sample floor declare 10 s"
        );
        assert!(windows(&hot).is_empty());
        assert_eq!(
            windows(&parquet),
            [
                ("small-aggregate-c1".to_owned(), 10),
                ("span-trace-c1".to_owned(), 10)
            ]
        );
        assert_eq!(
            steps(&hot, true),
            [
                "point-memtable-c1",
                "point-memtable-c64",
                "point-staged-c1",
                "small-aggregate-memtable-c1",
                "small-aggregate-staged-c1",
                "span-shredded-memtable-c1",
                "span-shredded-staged-c1",
                "span-long-tail-memtable-c1",
                "span-long-tail-staged-c1"
            ]
        );
        assert_eq!(steps(&hot, false), ["point-memtable-scaling"]);
        assert!(
            hot.controls["limits"]
                .as_str()
                .is_some_and(|limits| limits.contains("WYRD_MAX_FILE_RETENTION_TIME=86400")),
            "under the hot settings nothing ages out; only the benchmark control moves rows"
        );
        let reads = [
            "point-c1",
            "point-c64",
            "small-aggregate-c1",
            "full-scan-c1",
            "span-trace-c1",
            "span-trace-c64",
            "span-shredded-c1",
            "span-long-tail-c1",
        ];
        assert_eq!(steps(&parquet, true), reads);
        assert_eq!(
            steps(&parquet, false),
            ["point-scaling", "span-trace-scaling"]
        );
        assert!(
            writes.controls["fixture"]["native"]
                .as_str()
                .is_some_and(|fixture| fixture.starts_with("native-live"))
        );
        for (declaration, hot_settings) in [(&hot, true), (&writes, false), (&parquet, false)] {
            assert_eq!(
                declaration.controls["limits"]
                    .as_str()
                    .is_some_and(|limits| limits.contains("WYRD_MAX_FILE_SIZE_IN_MEMORY=16384")),
                hot_settings,
                "{} keeps every row in a memtable only under the hot settings",
                declaration.experiment
            );
        }
        assert!(
            writes.controls["limits"]
                .as_str()
                .is_some_and(|limits| limits.contains("WYRD_MAX_FILE_RETENTION_TIME=10")),
            "writes-parquet runs the production rotation with a 10 s retention"
        );
        assert!(applies(&writes, "point-p99-slo").is_empty());
        for (bifrost, point) in [(&hot, "point-memtable-c64"), (&parquet, "point-c64")] {
            assert_eq!(applies(bifrost, "point-p99-slo"), [point]);
            let slo = bifrost
                .criteria
                .iter()
                .find(|criterion| criterion.id == "point-p99-slo")
                .expect("point SLO");
            assert_eq!(slo.percentile, Some(99));
            assert!(
                matches!(slo.rule, Rule { op: Op::Lt, limit, .. } if limit == query::POINT_P99_MS)
            );
        }
        assert_eq!(applies(&parquet, "span-shredding"), ["span-shredded-c1"]);
        assert_eq!(applies(&parquet, "span-pruning"), ["span-trace-c1"]);
        assert_eq!(
            applies(&parquet, "scan-facts.scanned_bytes_per_query"),
            reads
        );
        assert!(applies(&hot, "scan-facts.scanned_bytes_per_query").is_empty());
        let floors: Vec<(&str, &str, f64)> = writes
            .criteria
            .iter()
            .filter_map(|criterion| match criterion.rule {
                Rule {
                    op: Op::Ge, limit, ..
                } if !criterion.metric.contains('.') => Some((
                    criterion.steps[0].as_str(),
                    criterion.metric.as_str(),
                    limit,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            floors,
            [
                ("native-write-peak", "rows_per_s", 200_000.0),
                ("otlp-spans-peak", "input_mib_per_cpu_s", 30.0),
                ("otlp-logs-peak", "input_mib_per_cpu_s", 30.0),
            ],
            "only the two approved sanity floors are absolute throughput limits"
        );

        let (record, calls) = execute(writes.clone(), bifrost_script(4.9)).await;
        assert!(
            record.validity.reasons.is_empty(),
            "{:?}",
            record.validity.reasons
        );
        assert_eq!(
            calls.len(),
            measured.len() * 4,
            "a warmup and three repetitions per step"
        );
        assert!(record.elapsed_seconds <= 480.0);
        let peak = record
            .steps
            .iter()
            .find(|step| step.id == "native-write-peak")
            .expect("native peak");
        assert_eq!(peak.status, Status::Derived);
        assert_eq!(peak.params.get("peak_of"), Some(&json!("native-write-c64")));
        assert_eq!(peak.params.get("clients"), Some(&json!(64)));
        assert_eq!(
            judged(&record, "native-write-peak", "native-peak-floor"),
            Some(Outcome::Met)
        );
        assert_eq!(
            judged(&record, "otlp-logs-peak", "otlp-logs-peak-floor"),
            Some(Outcome::Met)
        );
        let (record, calls) = execute(parquet.clone(), bifrost_script(4.9)).await;
        assert!(
            record.validity.reasons.is_empty(),
            "{:?}",
            record.validity.reasons
        );
        assert_eq!(calls.len(), reads.len() * 4);
        assert_eq!(
            judged(&record, "point-c64", "point-p99-slo"),
            Some(Outcome::Met)
        );
        assert_eq!(
            judged(&record, "point-c1", "point-p99-slo"),
            None,
            "64-client SLO only at 64"
        );
        assert_eq!(
            judged(&record, "span-shredded-c1", "span-shredding"),
            Some(Outcome::Met)
        );
        assert_eq!(
            judged(&record, "span-trace-c1", "span-pruning"),
            Some(Outcome::Met)
        );
        let (strict, _) = execute(parquet.clone(), bifrost_script(query::POINT_P99_MS)).await;
        assert_eq!(
            judged(&strict, "point-c64", "point-p99-slo"),
            Some(Outcome::Missed),
            "equality misses"
        );
        let unscanned: Script = Box::new(|step, _, repetition| {
            if step.id == "span-trace-c64" {
                repetition.set(
                    "scanned_bytes_per_query",
                    Reading::missing("no scan on the query's trace"),
                );
            }
        });
        let (unscanned, _) = execute(parquet.clone(), unscanned).await;
        assert_eq!(
            unscanned.verdict,
            Verdict::Invalid,
            "a settled query without its scan facts is INVALID evidence"
        );

        let subset = experiment(
            query::Experiment::Parquet,
            &["--steps", "point-c64,span-trace-c1"],
            HOST,
        );
        assert_eq!(
            subset.selection,
            Some(vec!["point-c64".to_owned(), "span-trace-c1".to_owned()])
        );
        let (partial, calls) = execute(subset, bifrost_script(4.9)).await;
        assert_eq!(calls.len(), 8);
        assert_eq!(partial.controls.selection.as_ref().map(Vec::len), Some(2));
        let omitted = partial
            .steps
            .iter()
            .filter(|step| step.status == Status::Omitted)
            .count();
        assert_eq!(
            omitted,
            partial.steps.len() - 2,
            "every unselected step, and every derived step over an incomplete sweep, is recorded omitted"
        );
        assert!(partial.render().contains("omitted by selection"));
        let mut unknown = parquet.clone();
        assert!(levels::select(&mut unknown, &line(&["--steps", "point-c2"])).is_err());

        let verification = declare(Engine::Verification, Level::One, &[], HOST, &root);
        assert!(
            verification.refusals().is_empty(),
            "{:?}",
            verification.refusals()
        );
        assert_eq!(verification.timing, timing);
        let languages: Vec<String> = ["", "python-", "typescript-"]
            .iter()
            .flat_map(|language| {
                let mut steps = sweep(
                    &format!("direct-verify-{language}"),
                    "",
                    &verification::CLIENTS,
                );
                steps.push(format!(
                    "direct-verify-{language}r{}",
                    verification::PACED_RATE
                ));
                steps
            })
            .collect();
        assert_eq!(steps(&verification, true), languages);
        assert_eq!(
            applies(&verification, "overhead-p99"),
            ["direct-verify-c64"]
        );
        assert_eq!(applies(&verification, "no-errors"), languages);
        assert_eq!(applies(&verification, "correct-verdicts"), languages);
        for metric in [
            "verifications_per_s_per_vcpu",
            "verifications_per_cpu_s",
            "cpu_us_per_verification",
            "overhead_p99_ms",
            "verifier_p99_ms",
        ] {
            assert!(verification.metric(metric).is_some(), "{metric}");
        }

        let gateway = declare(Engine::Gateway, Level::One, &[], HOST, &root);
        assert!(gateway.refusals().is_empty(), "{:?}", gateway.refusals());
        assert_eq!(gateway.timing, timing);
        let clients: Vec<u64> = gateway::CLIENTS
            .iter()
            .map(|clients| *clients as u64)
            .collect();
        let mut shapes = sweep("buffered-1kib-capture-metadata", ".", &clients);
        shapes.extend(sweep("streamed-1kib-capture-metadata", ".", &clients));
        shapes.extend(sweep("buffered-64kib-capture-metadata", ".", &clients));
        shapes.extend(sweep("buffered-64kib-capture-payload", ".", &clients));
        assert_eq!(steps(&gateway, true), shapes);
        assert_eq!(
            applies(&gateway, "overhead-end-samples"),
            sweep("streamed-1kib-capture-metadata", ".", &clients)
        );
        for every in [
            "overhead-samples",
            "capture-lost",
            "capture-shed",
            "capture-per-arrival",
            "no-errors",
        ] {
            assert_eq!(applies(&gateway, every).len(), 8, "{every}");
        }
        for metric in [
            "requests_per_s_per_vcpu",
            "requests_per_cpu_s",
            "cpu_us_per_request",
            "capture_bytes_per_s_per_vcpu",
            "capture_bytes_per_cpu_s",
        ] {
            assert!(gateway.metric(metric).is_some(), "{metric}");
        }

        for declaration in [&verification, &gateway] {
            let (record, _) = execute(declaration.clone(), Box::new(|_, _, _| {})).await;
            assert_eq!(record.verdict, Verdict::Valid, "{}", record.render());
        }
    }

    /// V2: one representative case of every engine shape keeps server
    /// latency, CPU-seconds, busy cores `C/T`, provisioned `P`, `W/T`,
    /// `(W/T)/P`, `W/C`, `C/W`, peak memory and every outcome count, plus
    /// write rows and uncompressed and OTLP wire bytes, query scan facts and
    /// capture bytes; each derived value recomputes from its own operands,
    /// the report row shows them, and a repetition without server CPU leaves
    /// every CPU-derived metric missing with a reason and the run INVALID,
    /// never a favourable zero.
    ///
    /// # Panics
    ///
    /// Panics when a case loses a required metric or derives it wrongly.
    #[tokio::test(start_paused = true)]
    async fn engine_cases_preserve_latency_cpu_and_core_throughput() {
        let root = repository();
        let bifrost = |experiment: query::Experiment| {
            declare(
                Engine::Bifrost,
                Level::One,
                &[experiment.name()],
                HOST,
                &root,
            )
        };
        let cases = [
            (
                bifrost(query::Experiment::WritesParquet),
                "otlp-spans-c64",
                "rows",
                vec![
                    "rows_per_s_per_vcpu",
                    "rows_per_cpu_s",
                    "cpu_us_per_row",
                    "stored_mib_per_s_per_vcpu",
                    "stored_mib_per_cpu_s",
                    "input_mib_per_s_per_vcpu",
                    "input_mib_per_cpu_s",
                    "memory_per_mib_s",
                ],
                vec![
                    "requests",
                    "errors",
                    "server_failures",
                    "rows",
                    "retained_mib",
                    "wire_bytes",
                    "wire_bytes_per_row",
                    "published_files",
                    "published_mib",
                    "wal_bytes_per_row",
                    "staged_bytes_per_row",
                    "published_bytes_per_row",
                    "wal_syncs",
                    "stage_syncs",
                    "flushes",
                    "flush_members",
                    "flushes_age",
                    "flushes_size",
                    "flushes_pressure",
                    "flushes_wal_cap",
                    "memtable_backlog_mib",
                    "staged_backlog_mib",
                ],
            ),
            (
                bifrost(query::Experiment::WritesParquet),
                "native-write-c1",
                "rows",
                vec![
                    "rows_per_s_per_vcpu",
                    "rows_per_cpu_s",
                    "cpu_us_per_row",
                    "stored_mib_per_cpu_s",
                ],
                vec![
                    "requests",
                    "errors",
                    "server_failures",
                    "rows",
                    "retained_mib",
                ],
            ),
            (
                bifrost(query::Experiment::Parquet),
                "point-c64",
                "queries",
                vec![
                    "queries_per_s_per_vcpu",
                    "queries_per_cpu_s",
                    "cpu_ms_per_query",
                ],
                vec![
                    "queries",
                    "errors",
                    "server_failures",
                    "wrong_results",
                    "scanned_rows_per_query",
                    "scanned_bytes_per_query",
                ],
            ),
            (
                bifrost(query::Experiment::Hot),
                "small-aggregate-memtable-c1",
                "queries",
                vec![
                    "queries_per_s_per_vcpu",
                    "queries_per_cpu_s",
                    "cpu_ms_per_query",
                ],
                vec!["queries", "errors", "server_failures", "wrong_results"],
            ),
            (
                declare(Engine::Verification, Level::One, &[], HOST, &root),
                "direct-verify-c64",
                "verifications",
                vec![
                    "verifications_per_s_per_vcpu",
                    "verifications_per_cpu_s",
                    "cpu_us_per_verification",
                ],
                vec![
                    "verifications",
                    "errors",
                    "server_failures",
                    "wrong",
                    "overhead_p99_ms",
                    "verifier_p99_ms",
                ],
            ),
            (
                declare(Engine::Gateway, Level::One, &[], HOST, &root),
                "buffered-64kib-capture-payload.c64",
                "requests",
                vec![
                    "requests_per_s_per_vcpu",
                    "requests_per_cpu_s",
                    "cpu_us_per_request",
                    "capture_bytes_per_s_per_vcpu",
                    "capture_bytes_per_cpu_s",
                ],
                vec![
                    "requests",
                    "arrivals",
                    "errors",
                    "server_failures",
                    "overhead_p99_ms",
                    "capture_staged",
                    "capture_dropped",
                    "capture_lost",
                    "capture_bytes",
                ],
            ),
        ];
        for (declaration, case, work, derived, raw) in cases {
            let name = format!("{} {case}", declaration.experiment);
            let (record, _) = execute(declaration.clone(), Box::new(|_, _, _| {})).await;
            let step = record
                .steps
                .iter()
                .find(|step| step.id == case)
                .unwrap_or_else(|| panic!("{name} is declared"));
            assert_eq!(step.repetitions.len(), 3, "{name}");
            for repetition in &step.repetitions {
                let read = |id: &str| {
                    repetition.reading(id).value.unwrap_or_else(|| {
                        panic!("{name} keeps `{id}`: {:?}", repetition.reading(id))
                    })
                };
                for id in ["p50_ms", "p95_ms", "p99_ms"].iter().chain(&raw) {
                    read(id);
                }
                let cpu = repetition.server_cpu_seconds.expect("server CPU");
                let vcpus = repetition.provisioned_vcpus.expect("provisioned vCPUs") as f64;
                let w = read(work);
                let t = repetition.seconds;
                assert!(
                    repetition.peak_memory_bytes.is_some(),
                    "{name} samples peak memory"
                );
                assert!(
                    repetition.driver_cpu_seconds.is_some(),
                    "{name} reads driver CPU apart"
                );
                let close = |id: &str, expected: f64| {
                    let got = read(id);
                    assert!(
                        (got - expected).abs() <= expected.abs() * 1e-9,
                        "{name} `{id}` = {got}, recomputed {expected}"
                    );
                };
                close("cores", cpu / t);
                close("rate", w / t);
                for id in &derived {
                    let metric = declaration
                        .metric(id)
                        .unwrap_or_else(|| panic!("{name} declares `{id}`"));
                    let operand = |work: &str| read(work);
                    match metric.derive.as_ref().expect("derived") {
                        Derive::PerVcpu { work, scale } => {
                            close(id, operand(work) / t / vcpus * scale);
                        }
                        Derive::PerCpu { work, scale } => close(id, operand(work) / cpu * scale),
                        Derive::CpuPer { work, scale } => close(id, cpu / operand(work) * scale),
                        Derive::MemoryPer { work } => close(
                            id,
                            repetition.peak_memory_bytes.expect("memory") as f64
                                / (operand(work) / t),
                        ),
                        other => panic!("{name} `{id}` derives {other:?}"),
                    }
                }
            }
            let report = record.render();
            let row = report
                .lines()
                .find(|line| line.starts_with(&format!("| {case} |")))
                .unwrap_or_else(|| panic!("{name} has a report row"));
            for id in derived.iter().take(3) {
                let unit = declaration.metric(id).expect("metric").unit.clone();
                assert!(row.contains(&unit), "{name} row shows {unit}: {row}");
            }
            assert!(row.contains("cores used") && row.contains("vCPU"), "{row}");
            if raw.contains(&"wire_bytes") {
                let cell = |id: &str| {
                    let unit = &declaration.metric(id).expect("metric").unit;
                    step.summary[id].median.cell(unit)
                };
                let at = |id: &str| row.find(&cell(id)).unwrap_or(usize::MAX);
                assert!(
                    at("input_mib_per_s_per_vcpu") < at("rows_per_s_per_vcpu")
                        && at("rows_per_s_per_vcpu") < at("stored_mib_per_s_per_vcpu"),
                    "{name} leads with client input MiB, then rows, and shows stored MiB last: {row}"
                );
            }

            let (unmeasured, _) = execute(
                declaration.clone(),
                Box::new(move |step, _, repetition| {
                    if step.id == case {
                        repetition.server_cpu_seconds = None;
                    }
                }),
            )
            .await;
            let step = unmeasured
                .steps
                .iter()
                .find(|step| step.id == case)
                .expect("case");
            for id in derived.iter().chain(&["cores"]) {
                let reading = step.repetitions[0].reading(id);
                if declaration.metric(id).is_some_and(|metric| {
                    !matches!(
                        metric.derive,
                        Some(
                            Derive::Rate { .. } | Derive::PerVcpu { .. } | Derive::MemoryPer { .. }
                        )
                    )
                }) {
                    assert!(
                        reading.value.is_none()
                            && reading
                                .reason
                                .as_deref()
                                .is_some_and(|reason| reason.contains("CPU")),
                        "{name} `{id}` without server CPU: {reading:?}"
                    );
                }
            }
            assert_eq!(unmeasured.verdict, Verdict::Invalid, "{name}");
        }
    }

    /// V11: L2 refuses an uncalibrated Bifrost run, calibrates from the
    /// newest compatible L1 record by the harmonic mix and never from a
    /// smoke record even moved into history, declares a fixed rate for its
    /// own smoke, runs every
    /// repetition through the whole stateful sequence, and judges
    /// concurrent SLO, backlog, drain, recovery, loss, and shedding at
    /// their boundaries even where isolated work passed.
    ///
    /// # Panics
    ///
    /// Panics when calibration or a phase judgment is wrong.
    #[tokio::test(start_paused = true)]
    async fn level_two_preserves_concurrent_work_and_recovery() {
        let timing = Level::Two.timing();
        assert_eq!(
            (
                timing.warmup_seconds,
                timing.repetition_seconds,
                timing.repetitions,
                timing.budget_seconds,
                timing.minimum_seconds
            ),
            (120, 360, 3, 1_800, 1_200)
        );
        let empty = tempfile::tempdir().expect("root");

        let uncalibrated = declare(Engine::Bifrost, Level::Two, &[], HOST, empty.path());
        let refusals: Vec<String> = uncalibrated
            .refusals()
            .into_iter()
            .map(|reason| reason.code)
            .collect();
        assert!(
            refusals.contains(&"calibration.missing".to_owned()),
            "{refusals:?}"
        );
        let (record, calls) = execute(uncalibrated, Box::new(|_, _, _| {})).await;
        assert_eq!(record.verdict, Verdict::Invalid);
        assert!(calls.is_empty(), "a refused declaration admits no work");

        let writes = declare(
            Engine::Bifrost,
            Level::One,
            &["writes-parquet"],
            HOST,
            &repository(),
        );
        let (l1, _) = execute(writes.clone(), bifrost_script(4.9)).await;
        let (elsewhere, _) = execute(
            declare(
                Engine::Bifrost,
                Level::One,
                &["writes-parquet"],
                OTHER_HOST,
                &repository(),
            ),
            bifrost_script(4.9),
        )
        .await;
        let base = declare(Engine::Bifrost, Level::Two, &[], HOST, empty.path());
        assert!(
            query::calibrate(std::slice::from_ref(&elsewhere), &base).is_err(),
            "another host never calibrates"
        );
        let calibration =
            query::calibrate(&[elsewhere, l1.clone()], &base).expect("compatible record");
        assert_eq!(
            calibration.rows_per_cpu_s,
            [300_000.0, 150_000.0, 600_000.0],
            "spans, logs, native peaks"
        );
        let mixed = 1.0 / (0.5 / 300_000.0 + 0.3 / 150_000.0 + 0.2 / 600_000.0);
        assert!((calibration.mixed_capacity() - mixed).abs() < 1e-6);

        let mut smoked = l1.clone();
        smoked.mode = Mode::Smoke;
        let relocated = tempfile::tempdir().expect("relocated");
        let smoke_path = smoked.publish(relocated.path()).expect("publish smoke");
        let history = relocated
            .path()
            .join("benchmarks/history/bifrost/writes-parquet");
        std::fs::create_dir_all(&history).expect("history");
        std::fs::rename(&smoke_path, history.join("moved.json")).expect("relocate");
        let relocated_l2 = declare(Engine::Bifrost, Level::Two, &[], HOST, relocated.path());
        assert!(
            relocated_l2
                .refusals()
                .iter()
                .any(|reason| reason.code == "calibration.missing"),
            "a smoke record moved into history never calibrates"
        );
        let smoke_l2 = declare(
            Engine::Bifrost,
            Level::Two,
            &["--smoke"],
            HOST,
            empty.path(),
        );
        assert!(smoke_l2.refusals().is_empty(), "{:?}", smoke_l2.refusals());
        assert!(smoke_l2.controls["calibration"].get("smoke").is_some());
        assert!(smoke_l2.variables["ingest_rows_per_s"].as_f64() > Some(0.0));

        let old = tempfile::tempdir().expect("old layout");
        let moved = old.path().join("benchmarks/bifrost/writes-parquet");
        std::fs::create_dir_all(&moved).expect("old history");
        std::fs::write(
            moved.join("old.json"),
            serde_json::to_vec(&l1).expect("record json"),
        )
        .expect("old record");
        assert!(
            declare(Engine::Bifrost, Level::Two, &[], HOST, old.path())
                .refusals()
                .iter()
                .any(|reason| reason.code == "calibration.missing"),
            "calibration never falls back to benchmarks/<engine>/<experiment>/"
        );

        let root = tempfile::tempdir().expect("root");
        let published = l1.publish(root.path()).expect("publish L1");
        assert!(
            published.starts_with(
                root.path()
                    .join("benchmarks/history/bifrost/writes-parquet")
            )
        );
        let bifrost = declare(
            Engine::Bifrost,
            Level::Two,
            &["--server-cores", "4"],
            HOST,
            root.path(),
        );
        assert!(bifrost.refusals().is_empty(), "{:?}", bifrost.refusals());
        let rate = bifrost.variables["ingest_rows_per_s"]
            .as_f64()
            .expect("rate");
        assert!((rate - 0.7 * mixed * 4.0).abs() < 1e-6);
        assert_eq!(bifrost.steps.len(), 1, "one stateful step");
        assert_eq!(
            bifrost.steps[0].params.get("query_clients"),
            Some(&json!(32))
        );
        assert_eq!(
            bifrost.controls["workload"]["dashboard_split"],
            json!({ "small": 0.6, "million": 0.4 })
        );

        let (record, calls) = execute(bifrost.clone(), Box::new(|_, _, _| {})).await;
        assert_eq!(record.verdict, Verdict::Valid, "{}", record.render());
        assert_eq!(
            calls.iter().map(|(_, phase)| *phase).collect::<Vec<_>>(),
            [
                Phase::Warmup,
                Phase::Repetition(0),
                Phase::Repetition(1),
                Phase::Repetition(2)
            ]
        );
        assert!(record.elapsed_seconds >= 1_200.0);
        for repetition in &record.steps[0].repetitions {
            for phase in [
                "capacity.point_p99_ms",
                "overload.queued",
                "recovery.point_p99_ms",
            ] {
                assert!(repetition.metrics.contains_key(phase), "{phase}");
            }
        }
        let from_repetition = |n: u8, metric: &'static str, value: f64| -> Script {
            Box::new(move |_, phase, repetition| {
                if matches!(phase, Phase::Repetition(index) if index >= n) {
                    repetition.set(metric, Reading::exact(value).with_samples(2_000));
                }
            })
        };
        let step = query::COMPETING;
        let concurrent = execute(
            bifrost.clone(),
            Box::new(|_, phase, repetition: &mut Repetition| {
                if phase != Phase::Warmup {
                    repetition.set(
                        "capacity.point_p99_ms",
                        Reading::exact(6.0).with_samples(2_000),
                    );
                }
            }),
        )
        .await
        .0;
        let (parquet, _) = execute(
            declare(
                Engine::Bifrost,
                Level::One,
                &["parquet"],
                HOST,
                &repository(),
            ),
            bifrost_script(4.9),
        )
        .await;
        assert_eq!(
            judged(&parquet, "point-c64", "point-p99-slo"),
            Some(Outcome::Met)
        );
        assert_eq!(
            (
                judged(&concurrent, step, "capacity.point-p99-slo"),
                concurrent.verdict
            ),
            (Some(Outcome::Missed), Verdict::Valid),
            "isolated success cannot excuse a concurrent miss"
        );
        for target in [
            "capacity.backlog-bounded",
            "queue.headroom.bytes-bounded",
            "queue.ack-delay.bytes-bounded",
        ] {
            assert_eq!(
                failing(&bifrost, target),
                (Some(Outcome::Missed), Verdict::Valid),
                "{target} is a target"
            );
        }
        for (metric, criterion, value) in [
            (
                "capacity.backlog_growth_s",
                "capacity.backlog-bounded",
                1.01,
            ),
            ("overload.queue_drain_s", "overload.queue-drained", 60.5),
            ("drain_s", "drained", 60.5),
            ("queue.headroom.refusals", "queue.headroom.no-refusals", 1.0),
            (
                "queue.ack-delay.row_mismatch",
                "queue.ack-delay.exactly-once",
                1.0,
            ),
        ] {
            let failed = execute(bifrost.clone(), from_repetition(1, metric, value))
                .await
                .0;
            assert_eq!(
                (judged(&failed, step, criterion), failed.verdict),
                failing(&bifrost, criterion),
                "{criterion}"
            );
        }
        let missed = execute(
            bifrost.clone(),
            Box::new(|_, phase, repetition: &mut Repetition| {
                if phase == Phase::Repetition(2)
                    && let Some(arrivals) = &mut repetition.arrivals
                {
                    arrivals.missed = 1;
                }
            }),
        )
        .await
        .0;
        assert_eq!(missed.verdict, Verdict::Invalid, "driver misses invalidate");

        let verification = declare(Engine::Verification, Level::Two, &[], HOST, empty.path());
        assert!(
            verification.refusals().is_empty(),
            "{:?}",
            verification.refusals()
        );
        let schedule = verification::Schedule::of(&verification.steps[0], Duration::from_secs(360))
            .expect("schedule");
        let stages = schedule.stages();
        assert_eq!(
            stages.map(|stage| (stage.start.as_secs(), stage.length.as_secs())),
            [(0, 150), (150, 60), (210, 150)]
        );
        assert!(
            (stages[1].direct_rate - schedule.direct_rate * schedule.overload_factor).abs() < 1e-9
        );
        assert_eq!(
            schedule.backlog_seconds(schedule.offered()).value,
            Some(1.0)
        );
        let (record, calls) = execute(verification.clone(), Box::new(|_, _, _| {})).await;
        assert_eq!(record.verdict, Verdict::Valid, "{}", record.render());
        assert_eq!(calls.len(), 4);
        let step = verification::COMPETING;
        for (metric, criterion, value) in [
            (
                "recovery.direct_overhead_p99_ms",
                "recovery-overhead-p99",
                verification::OVERHEAD_LIMIT_MS,
            ),
            ("capacity.backlog_growth_seconds", "capacity-backlog", 1.01),
            ("drain_seconds", "drain", 60.5),
            ("recovery.seconds", "recovery-time", 30.5),
            ("overload.errors", "overload-no-errors", 1.0),
            ("capacity.wrong", "capacity-correct-verdicts", 1.0),
        ] {
            let failed = execute(verification.clone(), from_repetition(0, metric, value))
                .await
                .0;
            assert_eq!(
                (judged(&failed, step, criterion), failed.verdict),
                failing(&verification, criterion),
                "{criterion}"
            );
        }

        let gateway = declare(Engine::Gateway, Level::Two, &[], HOST, empty.path());
        assert!(gateway.refusals().is_empty(), "{:?}", gateway.refusals());
        assert_eq!(
            gateway.controls["limits"]["slo_p99_ms"],
            json!({ "completion": 200.0, "first_token": 350.0, "stream": 1100.0 })
        );
        let overridden = declare(
            Engine::Gateway,
            Level::Two,
            &["--max-completion-ms", "150"],
            HOST,
            empty.path(),
        );
        assert!(matches!(
            overridden.criteria.iter().find(|criterion| criterion.metric == "capacity.completion_p99_ms").map(|criterion| &criterion.rule),
            Some(Rule { limit, .. }) if (*limit - 150.0).abs() < f64::EPSILON
        ));
        let phases = gateway::capacity::Phases::of(Duration::from_secs(360));
        assert_eq!(phases.overload_end(), Duration::from_secs(300));
        assert_eq!(phases.judged(), Duration::from_secs(330));
        assert_eq!(
            phases.phase(Duration::from_secs(239)),
            gateway::capacity::Period::Capacity
        );
        assert_eq!(
            phases.phase(Duration::from_secs(329)),
            gateway::capacity::Period::Overload
        );
        assert_eq!(
            phases.phase(Duration::from_secs(330)),
            gateway::capacity::Period::Recovery
        );
        let (record, _) = execute(gateway.clone(), Box::new(|_, _, _| {})).await;
        assert_eq!(record.verdict, Verdict::Valid, "{}", record.render());
        let step = gateway::CONTENTION;
        for (metric, criterion) in [
            ("capture.lost", "capture-lost"),
            (
                "capture.shed_outside_overload",
                "capture-shed-outside-overload",
            ),
            ("overload.unexpected", "overload-refusals"),
            ("undrained", "drained"),
        ] {
            let failed = execute(gateway.clone(), from_repetition(2, metric, 1.0))
                .await
                .0;
            assert_eq!(
                (judged(&failed, step, criterion), failed.verdict),
                failing(&gateway, criterion),
                "{criterion}"
            );
        }
        let shed = execute(gateway.clone(), from_repetition(2, "overload.shed", 5.0))
            .await
            .0;
        assert_eq!(
            shed.verdict,
            Verdict::Valid,
            "accounted shedding is allowed during overload"
        );
        let completion = execute(
            gateway.clone(),
            from_repetition(0, "recovery.completion_p99_ms", 200.5),
        )
        .await
        .0;
        assert_eq!(
            (
                judged(&completion, step, "recovery-completion"),
                completion.verdict
            ),
            (Some(Outcome::Missed), Verdict::Valid)
        );
    }

    /// V12: profile and shared flags parse, usage errors are refused;
    /// `report` regenerates a persisted record; and `results` writes every
    /// history file into one page, marking one that is not a current record
    /// and escaping embedded text.
    ///
    /// # Panics
    ///
    /// Panics when dispatch, forwarding, precedence, or reporting is wrong.
    #[tokio::test(start_paused = true)]
    async fn level_commands_preserve_records_and_exit_precedence() {
        let root = tempfile::tempdir().expect("root");
        for (arguments, mode) in [
            (&[][..], None),
            (&["--profile"], Some(ProfileMode::Both)),
            (&["--profile", "--smoke"], Some(ProfileMode::Both)),
            (&["--profile", "cpu"], Some(ProfileMode::Cpu)),
            (&["--profile", "heap", "--smoke"], Some(ProfileMode::Heap)),
            (&["--profile", "both"], Some(ProfileMode::Both)),
        ] {
            let arguments = line(arguments);
            assert_eq!(levels::profile(&arguments), Ok(mode), "{arguments:?}");
            assert_eq!(levels::known(&arguments, &[], &[]), Ok(()), "{arguments:?}");
        }
        for invalid in [
            &["--profile", "memory"][..],
            &["--profile", "--profile"],
            &["--smoke", "cpu"],
        ] {
            assert!(
                levels::known(&line(invalid), &[], &[]).is_err(),
                "{invalid:?}"
            );
        }
        let mut records = Vec::new();
        for engine in levels::ENGINES {
            let rest: &[&str] = if engine == Engine::Bifrost {
                &["writes-parquet"]
            } else {
                &[]
            };
            let declaration = declare(engine, Level::One, rest, OTHER_HOST, &repository());
            let script: Script = if engine == Engine::Verification {
                Box::new(|_, _, repetition| repetition.set("errors", Reading::exact(1.0)))
            } else {
                Box::new(|_, _, _| {})
            };
            records.push(execute(declaration, script).await.0);
        }
        let published: Vec<PathBuf> = records
            .iter()
            .map(|record| record.publish(root.path()).expect("publish"))
            .collect();
        assert_eq!(
            records.iter().map(Record::exit_code).collect::<Vec<_>>(),
            [0, 2, 0],
            "the invalid Verification record exits 2"
        );
        for path in &published {
            assert!(path.starts_with(root.path().join("benchmarks/history")));
            let record = Record::read(path).expect("record");
            let report = levels::report(path).expect("report");
            assert_eq!(report, record.render());
            let arguments = line(&["report", path.to_str().expect("path")]);
            assert_eq!(dispatch(&arguments, root.path()).await, 0);
            let path = path.to_str().expect("path");
            let compared = dispatch(&line(&["compare", path, path]), root.path()).await;
            assert_eq!(
                compared,
                record.exit_code(),
                "a VALID record compares with itself"
            );
        }

        let stale = root
            .path()
            .join("benchmarks/history/verification/direct-verify/19990101T000000Z-000000000.json");
        std::fs::write(
            &stale,
            br#"{"schema_version": 2, "engine": "verification", "note": "</script><b>"}"#,
        )
        .expect("write");
        let old = root.path().join("benchmarks/verification/direct-verify");
        std::fs::create_dir_all(&old).expect("old layout");
        std::fs::copy(&published[1], old.join("old.json")).expect("old record");
        let page = root.path().join("results.html");
        assert_eq!(
            levels::results(root.path(), &page),
            Ok(4),
            "results read benchmarks/history only, never the old layout"
        );
        let html = std::fs::read_to_string(&page).expect("page");
        assert!(!html.contains("/*RECORDS*/"), "the records fill the slot");
        assert_eq!(
            html.matches("</script>").count(),
            2,
            "embedded text cannot close the page's scripts"
        );
        assert_eq!(
            html.matches(r#""problem":null"#).count(),
            3,
            "every published record reads as current"
        );
        assert_eq!(
            html.matches(r#""problem":""#).count(),
            1,
            "a file that is not a current record is kept and marked"
        );
        assert_eq!(dispatch(&line(&["results"]), root.path()).await, 0);
        assert!(root.path().join(super::RESULTS).is_file());

        let malformed = root.path().join("malformed.json");
        std::fs::write(&malformed, b"{}").expect("write");
        let arguments = line(&["report", malformed.to_str().expect("path")]);
        assert_eq!(dispatch(&arguments, root.path()).await, 2);
        for usage in [
            &["l3"][..],
            &["l1", "--clients", "4"],
            &["l2"],
            &["l2", "nosuch"],
            &["l1", "bifrost-writes", "nosuch"],
            &["l1", "bifrost-writes", "--clients", "4"],
            &[
                "l1",
                "bifrost-writes",
                "writes",
                "--steps",
                "native-write-c1",
            ],
            &["smoke", "l1", "bifrost-writes"],
            &["l1", "--profile", "memory"],
            &["l1", "bifrost-writes", "--profile", "cpu", "cpu"],
            &[],
        ] {
            assert_eq!(dispatch(&line(usage), root.path()).await, 2, "{usage:?}");
        }
    }

    /// Driver startup installs the classification registry whether or not a
    /// log filter is set, and the recorder, before any client exists: a span
    /// labelled from benchmark metadata keeps its cohort, and a labelled
    /// client call records its logical call and attempt in that cohort.
    /// Starting again is not a second installation.
    ///
    /// # Panics
    ///
    /// Panics when startup fails, a label is lost, or the call is not
    /// recorded in its cohort.
    #[tokio::test]
    async fn client_cohorts_record_without_log_environment() {
        wyrd_capacity::capacity::install_tracing().expect("the only subscriber");
        super::start_benchmark().expect("the only recorder");
        super::start_benchmark().expect("starting again changes nothing");
        assert!(wyrd_benchmark::enabled());

        let span = tracing::info_span!("fixture.request");
        let mut headers = http::HeaderMap::new();
        headers.insert(
            wyrd_benchmark::CASE_HEADER,
            http::HeaderValue::from_static("direct-verify"),
        );
        headers.insert(
            wyrd_benchmark::PHASE_HEADER,
            http::HeaderValue::from_static("repetition-2"),
        );
        wyrd_benchmark::label_request(&span, &headers);
        let cohort = wyrd_benchmark::Cohort::of_span(&span);
        assert_eq!(
            (cohort.case(), cohort.phase()),
            ("direct-verify", "repetition-2"),
            "the registry keeps span labels without a log layer"
        );

        let transport = answered().await;
        let before = wyrd_benchmark::snapshot();
        wyrd_client::transport::trace::with_benchmark_labels(
            "direct-verify",
            "repetition-1",
            transport.request_json::<serde_json::Value, serde_json::Value>(
                reqwest::Method::GET,
                "/v1/probe",
                None,
            ),
        )
        .await
        .expect("the call succeeds");
        let interval = wyrd_benchmark::snapshot()
            .since(&before)
            .expect("one process");
        for boundary in ["client.http", "client.http.attempt"] {
            assert!(
                interval
                    .series
                    .iter()
                    .any(|series| series.boundary == boundary
                        && series.outcome == wyrd_benchmark::SUCCESS
                        && series.case == "direct-verify"
                        && series.phase == "repetition-1"
                        && series.count == 1),
                "{boundary} keeps its cohort"
            );
        }
        assert_eq!(interval.dropped, 0);
    }

    /// Calls `path` on `transport` as `case` admitted in `phase`, returning
    /// whether it succeeded.
    async fn labelled(
        transport: &wyrd_client::transport::HttpTransport,
        (case, phase): (&'static str, &'static str),
        path: &str,
    ) -> bool {
        wyrd_client::transport::trace::with_benchmark_labels(
            case,
            phase,
            transport.request_json::<serde_json::Value, serde_json::Value>(
                reqwest::Method::GET,
                path,
                None,
            ),
        )
        .await
        .is_ok()
    }

    /// A driver population is read from the driver's own recorder and kept
    /// as [`Role::Driver`] evidence beside the server's [`Role::Server`]
    /// window, and a driver snapshot never differences against a server
    /// snapshot, so neither process's observations pass for the other's.
    ///
    /// # Panics
    ///
    /// Panics when a population loses its role, a cross-process difference
    /// is accepted, or the driver call is not reconciled.
    #[tokio::test]
    async fn driver_and_server_snapshots_keep_distinct_process_populations() {
        use wyrd_capacity::capacity::{Expected, Population};
        use wyrd_capacity::experiment::Role;

        wyrd_capacity::capacity::install_tracing().expect("the only subscriber");
        super::start_benchmark().expect("the only recorder");
        let transport = answered().await;
        let cohort = ("direct-verify", "repetition-1");
        let before = wyrd_benchmark::snapshot();
        assert!(labelled(&transport, cohort, "/v1/probe").await);
        let owed = [Expected {
            boundary: "client.http",
            outcome: wyrd_benchmark::SUCCESS,
            case: cohort.0,
            phase: cohort.1,
            count: 1,
        }];
        let driver = Population::collect_driver(&before, &owed).await;
        assert!(driver.invalid.is_empty(), "{:?}", driver.invalid);
        assert_eq!(driver.role, Role::Driver);
        assert_eq!(driver.only(cohort.0, cohort.1).role, Role::Driver);

        let mut server_before = before.clone();
        server_before.process = format!("{}-server", before.process);
        let mut server_after = server_before.clone();
        server_after.taken_ns += 1;
        assert!(
            Population::between(&before, server_after.clone()).is_err(),
            "a driver snapshot never differences against a server's"
        );
        let server = Population::between(&server_before, server_after).expect("one process");
        assert_eq!(server.role, Role::Server);

        let mut repetition = Repetition::default();
        server.validate(&mut repetition, "window");
        driver.validate(&mut repetition, "window");
        let roles: Vec<_> = repetition
            .timings
            .iter()
            .map(|timing| timing.role)
            .collect();
        assert_eq!(roles, [Role::Server, Role::Driver]);
        assert!(
            repetition
                .reconciliation
                .iter()
                .all(|reconciled| reconciled.role == Role::Driver && reconciled.recorded == 1)
        );
        assert!(repetition.observations[0].starts_with("server timing"));
        assert!(repetition.observations[1].starts_with("driver timing"));
    }

    /// A driver window owes each phase its own completed calls: failed calls
    /// are counted beside the owed success count rather than inside it, and a
    /// cohort owed more or fewer calls than recorded makes the population
    /// invalid with its recorded count kept.
    ///
    /// # Panics
    ///
    /// Panics when a phase's completions or failures are miscounted, or a
    /// mismatched cohort is accepted.
    #[tokio::test]
    async fn driver_phase_counts_reconcile_completed_and_failed_calls() {
        use wyrd_capacity::capacity::{Expected, Population};

        wyrd_capacity::capacity::install_tracing().expect("the only subscriber");
        super::start_benchmark().expect("the only recorder");
        let transport = serving(|line| !line.contains("/refused")).await;
        let (case, first, second) = ("direct-verify", "repetition-1", "repetition-2");
        let before = wyrd_benchmark::snapshot();
        for (path, succeeds) in [
            ("/v1/probe", true),
            ("/v1/refused", false),
            ("/v1/probe", true),
        ] {
            assert_eq!(labelled(&transport, (case, first), path).await, succeeds);
        }
        assert!(labelled(&transport, (case, second), "/v1/probe").await);
        let owed = |phase, count| Expected {
            boundary: "client.http",
            outcome: wyrd_benchmark::SUCCESS,
            case,
            phase,
            count,
        };
        let driver = Population::collect_driver(&before, &[owed(first, 2), owed(second, 1)]).await;
        assert!(driver.invalid.is_empty(), "{:?}", driver.invalid);
        for (phase, completed, failed) in [(first, 2, 1), (second, 1, 0)] {
            let cohort = driver.only(case, phase);
            assert_eq!(
                cohort
                    .elapsed("client.http", wyrd_benchmark::SUCCESS)
                    .map(|d| d.len()),
                Some(completed),
                "{phase}"
            );
            assert_eq!(
                cohort.others("client.http", wyrd_benchmark::SUCCESS),
                failed,
                "{phase}"
            );
        }

        let (earlier, later) = driver.snapshots.clone().expect("the window's snapshots");
        let mut overdue = Population::between(&earlier, later).expect("one process");
        overdue.expect(&[owed(first, 3)]);
        assert_eq!(overdue.invalid.len(), 1, "{:?}", overdue.invalid);
        assert_eq!(overdue.reconciliation[0].recorded, 2);
    }

    /// Building and calling an ordinary client installs neither a recorder
    /// nor a subscriber and records nothing, so benchmark startup afterwards
    /// still finds no other backend.
    ///
    /// # Panics
    ///
    /// Panics when the client installs or records anything.
    #[tokio::test]
    async fn ordinary_clients_do_not_install_or_record_benchmarks() {
        let before = wyrd_benchmark::snapshot();
        let transport = answered().await;
        let _clone = transport.clone();
        let _: serde_json::Value = transport
            .request_json(
                reqwest::Method::GET,
                "/v1/probe",
                None::<&serde_json::Value>,
            )
            .await
            .expect("the call succeeds");
        assert!(!wyrd_benchmark::enabled());
        assert!(
            !tracing::dispatcher::has_been_set(),
            "no subscriber installed"
        );
        let interval = wyrd_benchmark::snapshot()
            .since(&before)
            .expect("one process");
        assert!(interval.series.is_empty() && interval.metrics.is_empty());
        super::start_benchmark().expect("no other recorder was installed");
    }

    /// Every engine's L1 and L2 consumer reads its judged timings, scan
    /// facts, diagnostic histograms, counters, gauges, and backlog from one
    /// pair of benchmark snapshots with only the benchmark recorder
    /// installed: no Prometheus recorder can install beside it, and no
    /// exposition is rendered or parsed.
    ///
    /// # Panics
    ///
    /// Panics when a Prometheus recorder installs, or a consumer reads a
    /// timing, count, gauge, or diagnostic other than the one recorded.
    #[test]
    fn all_engine_consumers_read_benchmark_snapshots_without_prometheus() {
        use std::time::Duration;

        use wyrd_capacity::capacity::{Population, QUERY_BOUNDARY};
        use wyrd_capacity::release_server::Metrics;

        use crate::gateway::run::{Durable, Integrity};
        use crate::verification::run as verify;

        wyrd_benchmark::install().expect("the benchmark recorder installs");
        assert!(
            metrics_exporter_prometheus::PrometheusBuilder::new()
                .install_recorder()
                .is_err(),
            "the benchmark recorder is the only one"
        );
        let before = wyrd_benchmark::snapshot();
        let first = Metrics::of_snapshot(&before).expect("a complete snapshot");
        let span = tracing::Span::none();
        let ms = Duration::from_millis;

        // Bifrost: query and write timings, scan facts, ingest counters, and
        // memtable and Oracle slot gauges.
        wyrd_benchmark::record_timing(&span, QUERY_BOUNDARY, "success", ms(2), None);
        wyrd_benchmark::record_scan(&span, "success", Some(10), Some(100));
        metrics::counter!("bifrost_scribe_memtable_bytes_inserted_total").increment(64);
        metrics::counter!("oracle_query_files_scanned_total").increment(3);
        metrics::gauge!("bifrost_scribe_active_memtable_bytes").set(5.0);
        metrics::gauge!("bifrost_oracle_local_slot_units", "kind" => "limit").set(8.0);
        // Verification: direct timings and phases, submission and queue-wait
        // histograms, Scribe acknowledgements, backlog gauges, and losses.
        wyrd_benchmark::record_timing_parts(
            &span,
            "verification.direct",
            "completed",
            ms(3),
            Some(ms(1)),
            &[("verification.direct.engine", ms(2))],
        );
        metrics::histogram!(verify::SUBMIT, "outcome" => "staged").record(0.001);
        metrics::histogram!(verify::QUEUE_WAIT, "origin" => "manual").record(0.002);
        metrics::histogram!(verify::SCRIBE_ACK).record(0.003);
        wyrd_benchmark::record_timing(&span, verify::SCRIBE_WRITE, "success", ms(3), None);
        metrics::gauge!("wyrd_verification_queue_depth").set(3.0);
        metrics::gauge!("wyrd_verification_queue_depth").decrement(1.0);
        metrics::gauge!("outbox_pending", "outbox" => "scribe").set(1.0);
        metrics::counter!("outbox_events_lost_total", "outbox" => "scribe", "reason" => "shed")
            .increment(1);
        // Gateway: handoff timings, capture and outbox write counts, the
        // accounting phase's observation count, and the active-call gauge.
        wyrd_benchmark::record_timing(&span, "gateway.buffered", "succeeded", ms(4), Some(ms(1)));
        metrics::counter!("wyrd_gateway_capture_total", "outcome" => "staged").increment(2);
        metrics::counter!("wyrd_gateway_capture_total", "outcome" => "dropped").increment(1);
        metrics::histogram!("outbox_write_seconds", "outbox" => "scribe").record(0.000_5);
        metrics::counter!("outbox_items_written_total", "outbox" => "scribe").increment(2);
        metrics::counter!("outbox_bytes_written_total", "outbox" => "scribe").increment(256);
        metrics::histogram!("wyrd_gateway_phase_duration_seconds", "phase" => "account")
            .record(0.000_1);
        metrics::gauge!("wyrd_gateway_active_calls").set(0.0);

        let after = wyrd_benchmark::snapshot();
        let last = Metrics::of_snapshot(&after).expect("a complete snapshot");
        let population = Population::between(&before, after).expect("one process");
        assert!(population.invalid.is_empty(), "{:?}", population.invalid);
        let grew =
            |family: &str, labels: &[&str]| last.sum(family, labels) - first.sum(family, labels);

        assert_eq!(population.count(QUERY_BOUNDARY), 1);
        assert_eq!(population.scans.len(), 1);
        assert_eq!(
            grew("bifrost_scribe_memtable_bytes_inserted_total", &[]),
            64.0
        );
        assert_eq!(grew("oracle_query_files_scanned_total", &[]), 3.0);
        assert_eq!(last.sum("bifrost_scribe_active_memtable_bytes", &[]), 5.0);
        assert_eq!(
            last.sum("bifrost_oracle_local_slot_units", &["kind=\"limit\""]),
            8.0
        );

        assert!(
            population
                .residuals("verification.direct", "completed")
                .is_ok()
        );
        assert!(verify::observed_components(&population));
        assert_eq!(verify::components(&population, 1).len(), 2);
        for histogram in [
            population.histogram(verify::SUBMIT, &[verify::STAGED]),
            population.histogram(verify::QUEUE_WAIT, &[verify::SUBMITTED]),
        ] {
            assert_eq!(verify::mean_ms(histogram).samples, Some(1));
        }
        assert_eq!(
            verify::mean_ms(verify::acknowledgements(&population)).samples,
            Some(2)
        );
        assert_eq!(verify::backlog(&last), 3.0, "two queued and one pending");
        assert_eq!(verify::lost_writes(&first, &last).value, Some(1.0));

        assert_eq!(
            population
                .residuals("gateway.buffered", "succeeded")
                .map(|residuals| residuals.len()),
            Ok(1)
        );
        let integrity = Integrity::between(&first, &last);
        assert_eq!(
            (
                integrity.staged,
                integrity.dropped,
                integrity.written,
                integrity.shed
            ),
            (2.0, 1.0, 1.0, 1.0)
        );
        assert_eq!(integrity.unwritten(), None);
        assert_eq!(
            Durable::between(&first, &last),
            Durable {
                items: 2.0,
                bytes: 256.0
            }
        );
        assert_eq!(
            grew(
                "wyrd_gateway_phase_duration_seconds_count",
                &["phase=\"account\""]
            ),
            1.0,
            "admitted calls are the accounting phase's observations"
        );
        assert_eq!(last.sum("wyrd_gateway_active_calls", &[]), 0.0);
    }

    /// Timing boundaries a group of requests reaches, each with every closed
    /// outcome its owner records.
    type Reach = &'static [(&'static str, &'static [&'static str])];

    /// `bifrost.scribe.write` and the part boundaries every acknowledged
    /// write records beside it, always `success` (`scribe/profile.rs`).
    const SCRIBE: Reach = &[
        ("bifrost.scribe.write", &["success"]),
        ("bifrost.scribe.write.admission", &["success"]),
        ("bifrost.scribe.write.decode", &["success"]),
        ("bifrost.scribe.write.preprocess", &["success"]),
        ("bifrost.scribe.write.shard_wait", &["success"]),
        ("bifrost.scribe.write.wal_append", &["success"]),
        ("bifrost.scribe.write.wal_sync", &["success"]),
        ("bifrost.scribe.write.visibility", &["success"]),
        ("bifrost.scribe.write.ack", &["success"]),
    ];

    /// A public query: `QueryTiming` records its terminal, or `cancelled`
    /// when it drops first (`query/routes.rs`).
    const QUERY: Reach = &[("bifrost.query", &["success", "failed", "cancelled"])];

    /// A native write's Gate lifecycle outcomes (`gate/mod.rs`).
    const GATE: Reach = &[(
        "bifrost.gate.write",
        &["success", "rejected", "failed", "cancelled"],
    )];

    /// An OTLP traces export and its decode (`grpc/otlp.rs`).
    const TRACES: Reach = &[
        ("bifrost.otlp.traces", &["success", "failed"]),
        ("bifrost.otlp.traces.decode", &["success"]),
    ];

    /// An OTLP logs export and its decode (`grpc/otlp.rs`).
    const LOGS: Reach = &[
        ("bifrost.otlp.logs", &["success", "failed"]),
        ("bifrost.otlp.logs.decode", &["success"]),
    ];

    /// A direct Verification execution and each phase part it records,
    /// `completed` or `cancelled` on drop (`verification/telemetry.rs`).
    const DIRECT: Reach = &[
        ("verification.direct", &["completed", "cancelled"]),
        ("verification.direct.admit", &["completed", "cancelled"]),
        ("verification.direct.load", &["completed", "cancelled"]),
        (
            "verification.direct.input_read",
            &["completed", "cancelled"],
        ),
        ("verification.direct.setup", &["completed", "cancelled"]),
        ("verification.direct.prepare", &["completed", "cancelled"]),
        ("verification.direct.engine", &["completed", "cancelled"]),
        ("verification.direct.stage", &["completed", "cancelled"]),
        (
            "verification.direct.settlement",
            &["completed", "cancelled"],
        ),
        ("verification.direct.outside", &["completed", "cancelled"]),
        (
            "verification.direct.outside.before",
            &["completed", "cancelled"],
        ),
        (
            "verification.direct.outside.between",
            &["completed", "cancelled"],
        ),
        (
            "verification.direct.outside.after",
            &["completed", "cancelled"],
        ),
    ];

    /// Every Gateway call outcome (`wyrd_gateway::outcome_name`).
    const CALL: &[&str] = &["succeeded", "failed", "cancelled", "timed_out"];

    /// A buffered Gateway call's handoff.
    const BUFFERED: Reach = &[("gateway.buffered", CALL)];

    /// A streamed Gateway call's head and end handoffs.
    const STREAMED: Reach = &[("gateway.stream.head", CALL), ("gateway.stream.end", CALL)];

    /// Every driver observation's terminal outcome (`wyrd_benchmark`).
    const OBSERVED: &[&str] = &["success", "error", "cancelled"];

    /// An SDK buffered call and its attempts (`wyrd-client` `transport/http.rs`).
    const SDK: Reach = &[("client.http", OBSERVED), ("client.http.attempt", OBSERVED)];

    /// An SDK `verify` flow (`wyrd-client` `observe/mod.rs`).
    const VERIFY: Reach = &[("client.verify", OBSERVED)];

    /// A raw Gateway call and its one attempt (`gateway/workload.rs`).
    const GATEWAY_CALL: Reach = &[
        ("client.gateway", OBSERVED),
        ("client.http.attempt", OBSERVED),
    ];

    /// A raw streamed Gateway call's head (`gateway/workload.rs`).
    const HEAD: Reach = &[("client.gateway.head", OBSERVED)];

    /// A local provider fixture answer (`gateway_capture.rs`).
    const FIXTURE: Reach = &[("fixture.upstream", OBSERVED)];

    /// Driver roots and the components each reaches, recorded per cohort in
    /// [`wyrd_benchmark::COMPONENT_SECONDS`].
    type Parts = &'static [(&'static str, &'static [&'static str])];

    /// An SDK buffered call's components.
    const SDK_PARTS: Parts = &[(
        "client.http",
        &["serialize", "auth", "send", "backoff", "body", "decode"],
    )];

    /// An SDK `verify` flow's components, with its request's.
    const VERIFY_PARTS: Parts = &[
        ("client.verify", &["prepare"]),
        (
            "client.http",
            &["serialize", "auth", "send", "backoff", "body", "decode"],
        ),
    ];

    /// A raw Gateway call's components.
    const GATEWAY_PARTS: Parts = &[("client.gateway", &["send", "body", "decode"])];

    /// A fixture answer's components.
    const FIXTURE_PARTS: Parts = &[("fixture.upstream", &["parse", "answer"])];

    /// The only Oracle outcome that records scan facts (`oracle/mod.rs`).
    const SCANNED: &[&str] = &["success"];

    /// Every L1 repetition phase ([`Phase::label`]).
    const L1: &[&str] = &["warmup", "repetition-1", "repetition-2", "repetition-3"];

    /// Every L2 admission phase.
    const L2: &[&str] = &["capacity", "overload", "recovery"];

    /// The case label of each Bifrost read.
    const READS: &[&str] = &[
        "point-lookup",
        "small-aggregate",
        "million-aggregate",
        "table-aggregate",
        "full-scan",
        "trace-lookup",
        "shredded-filter",
        "long-tail-filter",
    ];

    /// The case label of each competing L2 read, its probe included.
    const COMPETING_READS: &[&str] = &[
        "point-lookup",
        "small-aggregate",
        "million-aggregate",
        "table-aggregate",
        "full-scan",
        "probe",
    ];

    /// One benchmark server process's reachable series: each labelled group
    /// of cases and the boundaries its requests reach, in every phase; the
    /// unlabelled setup, fixture, and background work; and the cases whose
    /// queries record scan facts.
    struct Lifetime {
        /// The engine, level, and experiment it serves.
        name: &'static str,
        /// The phases its driver labels requests with.
        phases: &'static [&'static str],
        /// Each group of cases and the boundaries they reach.
        labelled: Vec<(&'static [&'static str], Vec<Reach>)>,
        /// Boundaries unlabelled work reaches.
        unlabelled: Vec<Reach>,
        /// The cases whose queries record scan facts.
        scanned: &'static [&'static str],
        /// Each group of cases and the root components they reach.
        parts: Vec<(&'static [&'static str], Vec<Parts>)>,
        /// Root components unlabelled work reaches.
        unlabelled_parts: Vec<Parts>,
    }

    impl Lifetime {
        /// Every distinct timing series key it can open.
        fn timings(&self) -> Vec<(&'static str, &'static str, &'static str, &'static str)> {
            let keys = |reaches: &[Reach]| -> Vec<(&'static str, &'static str)> {
                reaches
                    .iter()
                    .flat_map(|reach| reach.iter())
                    .flat_map(|(boundary, outcomes)| {
                        outcomes.iter().map(move |outcome| (*boundary, *outcome))
                    })
                    .collect()
            };
            let mut series: Vec<_> = keys(&self.unlabelled)
                .into_iter()
                .map(|(boundary, outcome)| {
                    (
                        boundary,
                        outcome,
                        wyrd_benchmark::UNLABELLED,
                        wyrd_benchmark::UNLABELLED,
                    )
                })
                .collect();
            for (cases, reaches) in &self.labelled {
                let keys = keys(reaches);
                for case in *cases {
                    for phase in self.phases {
                        series.extend(
                            keys.iter()
                                .map(|(boundary, outcome)| (*boundary, *outcome, *case, *phase)),
                        );
                    }
                }
            }
            series.sort_unstable();
            series.dedup();
            series
        }

        /// Every distinct component histogram key it can open: boundary,
        /// component, case, and phase.
        fn components(&self) -> Vec<(&'static str, &'static str, &'static str, &'static str)> {
            let keys = |parts: &[Parts]| -> Vec<(&'static str, &'static str)> {
                parts
                    .iter()
                    .flat_map(|parts| parts.iter())
                    .flat_map(|(boundary, components)| {
                        components
                            .iter()
                            .map(move |component| (*boundary, *component))
                    })
                    .collect()
            };
            let mut series: Vec<_> = keys(&self.unlabelled_parts)
                .into_iter()
                .map(|(boundary, component)| {
                    (
                        boundary,
                        component,
                        wyrd_benchmark::UNLABELLED,
                        wyrd_benchmark::UNLABELLED,
                    )
                })
                .collect();
            for (cases, parts) in &self.parts {
                let keys = keys(parts);
                for case in *cases {
                    for phase in self.phases {
                        series.extend(
                            keys.iter().map(|(boundary, component)| {
                                (*boundary, *component, *case, *phase)
                            }),
                        );
                    }
                }
            }
            series.sort_unstable();
            series.dedup();
            series
        }

        /// Every distinct scan series key it can open, unlabelled queries
        /// included.
        fn scans(&self) -> Vec<(&'static str, &'static str, &'static str)> {
            let mut scans: Vec<_> = SCANNED
                .iter()
                .map(|outcome| {
                    (
                        *outcome,
                        wyrd_benchmark::UNLABELLED,
                        wyrd_benchmark::UNLABELLED,
                    )
                })
                .collect();
            for case in self.scanned {
                for phase in self.phases {
                    scans.extend(SCANNED.iter().map(|outcome| (*outcome, *case, *phase)));
                }
            }
            scans
        }
    }

    /// Every declared engine and level's server process: each Bifrost L1
    /// experiment starts its own server, as do Bifrost L2, each
    /// Verification level, and each Gateway level.
    fn lifetimes() -> Vec<Lifetime> {
        let bifrost: Vec<Reach> = vec![QUERY, GATE, SCRIBE, TRACES, LOGS];
        let writes = || {
            vec![
                (&["native-write"][..], vec![GATE, SCRIBE]),
                (&["otlp-spans", "otlp-spans-1k"][..], vec![TRACES, SCRIBE]),
                (&["otlp-logs"][..], vec![LOGS, SCRIBE]),
            ]
        };
        let mut competing = writes();
        competing.push((COMPETING_READS, vec![QUERY]));
        let lifetime = |name, phases, labelled, unlabelled, scanned| Lifetime {
            name,
            phases,
            labelled,
            unlabelled,
            scanned,
            parts: Vec::new(),
            unlabelled_parts: Vec::new(),
        };
        let driver = |name, phases, labelled, unlabelled, parts| Lifetime {
            name,
            phases,
            labelled,
            unlabelled,
            scanned: &[],
            parts,
            unlabelled_parts: vec![SDK_PARTS, FIXTURE_PARTS],
        };
        let reads = |cases: &'static [&'static str]| vec![(cases, vec![SDK])];
        let mut writes_reads: Vec<(&'static [&'static str], Vec<Reach>)> = vec![(
            &["native-write", "otlp-spans", "otlp-spans-1k", "otlp-logs"][..],
            vec![SDK],
        )];
        writes_reads.push((COMPETING_READS, vec![SDK]));
        let verifications: &'static [&'static str] = &["direct-verify", "direct-verify-model"];
        let gateway_cases: &'static [&'static str] = &[
            "buffered-1kib-capture-metadata",
            "buffered-64kib-capture-metadata",
            "buffered-64kib-capture-payload",
        ];
        let streamed: &'static [&'static str] = &["streamed-1kib-capture-metadata"];
        let gateway_driver = |name, phases, buffered: &'static [&'static str]| {
            driver(
                name,
                phases,
                vec![
                    (buffered, vec![GATEWAY_CALL, FIXTURE]),
                    (streamed, vec![GATEWAY_CALL, HEAD, FIXTURE]),
                ],
                vec![SDK, FIXTURE],
                vec![
                    (buffered, vec![GATEWAY_PARTS, FIXTURE_PARTS]),
                    (streamed, vec![GATEWAY_PARTS, FIXTURE_PARTS]),
                ],
            )
        };
        let drivers = vec![
            driver(
                "l1 bifrost writes-parquet driver",
                L1,
                reads(&["native-write", "otlp-spans", "otlp-spans-1k", "otlp-logs"]),
                vec![SDK],
                vec![(
                    &["native-write", "otlp-spans", "otlp-spans-1k", "otlp-logs"][..],
                    vec![SDK_PARTS],
                )],
            ),
            driver(
                "l1 bifrost hot or parquet driver",
                L1,
                reads(READS),
                vec![SDK],
                vec![(READS, vec![SDK_PARTS])],
            ),
            driver(
                "l2 bifrost driver",
                L2,
                writes_reads.clone(),
                vec![SDK],
                writes_reads
                    .iter()
                    .map(|(cases, _)| (*cases, vec![SDK_PARTS]))
                    .collect(),
            ),
            driver(
                "l1 verification driver",
                L1,
                vec![(verifications, vec![VERIFY, SDK, FIXTURE])],
                vec![SDK, FIXTURE],
                vec![(verifications, vec![VERIFY_PARTS, FIXTURE_PARTS])],
            ),
            driver(
                "l2 verification driver",
                L2,
                vec![(verifications, vec![VERIFY, SDK, FIXTURE])],
                vec![SDK, FIXTURE],
                vec![(verifications, vec![VERIFY_PARTS, FIXTURE_PARTS])],
            ),
            gateway_driver("l1 gateway driver", L1, gateway_cases),
            gateway_driver("l2 gateway driver", L2, &["buffered-1kib-capture-metadata"]),
        ];
        let mut lifetimes = vec![
            lifetime(
                "l1 bifrost writes-parquet",
                L1,
                writes(),
                bifrost.clone(),
                &[],
            ),
            lifetime(
                "l1 bifrost hot",
                L1,
                vec![(READS, vec![QUERY])],
                bifrost.clone(),
                READS,
            ),
            lifetime(
                "l1 bifrost parquet",
                L1,
                vec![(READS, vec![QUERY])],
                bifrost.clone(),
                READS,
            ),
            lifetime("l2 bifrost", L2, competing, bifrost, COMPETING_READS),
            lifetime(
                "l1 verification",
                L1,
                vec![(verifications, vec![DIRECT])],
                vec![DIRECT, QUERY, SCRIBE],
                &[],
            ),
            lifetime(
                "l2 verification",
                L2,
                vec![(verifications, vec![DIRECT])],
                vec![DIRECT, QUERY, SCRIBE],
                &[],
            ),
            lifetime(
                "l1 gateway",
                L1,
                vec![
                    (
                        &[
                            "buffered-1kib-capture-metadata",
                            "buffered-64kib-capture-metadata",
                            "buffered-64kib-capture-payload",
                        ][..],
                        vec![BUFFERED],
                    ),
                    (&["streamed-1kib-capture-metadata"][..], vec![STREAMED]),
                ],
                vec![BUFFERED, STREAMED, QUERY, SCRIBE],
                &[],
            ),
            lifetime(
                "l2 gateway",
                L2,
                vec![
                    (&["buffered-1kib-capture-metadata"][..], vec![BUFFERED]),
                    (&["streamed-1kib-capture-metadata"][..], vec![STREAMED]),
                ],
                vec![BUFFERED, STREAMED, QUERY, SCRIBE],
                &[],
            ),
        ];
        lifetimes.extend(drivers);
        lifetimes
    }

    /// Every declared engine and level's server and driver process fits the
    /// timing, scan, and component series bounds: each lifetime's reachable
    /// cases, phases, outcomes, parts, and root components, setup and
    /// background work included, are at most the bound, and the largest are
    /// all retained with nothing dropped. Lifetimes are separate processes,
    /// so each is held against the bounds alone; the largest timing, scan,
    /// and component footprints are recorded together, since they fill
    /// separate bounds.
    ///
    /// # Panics
    ///
    /// Panics when a lifetime exceeds a bound, or a recorded series is
    /// dropped or not retained.
    #[test]
    fn declared_workloads_fit_recording_bounds() {
        wyrd_benchmark::install().expect("the benchmark recorder installs");
        let lifetimes = lifetimes();
        for lifetime in &lifetimes {
            let (timings, scans, components) = (
                lifetime.timings().len(),
                lifetime.scans().len(),
                lifetime.components().len(),
            );
            assert!(
                timings <= wyrd_benchmark::MAX_SERIES
                    && scans <= wyrd_benchmark::MAX_SCAN_SERIES
                    && components <= wyrd_benchmark::MAX_METRIC_SERIES,
                "{}: {timings} timing, {scans} scan, and {components} component series",
                lifetime.name
            );
        }
        let widest = |footprint: fn(&Lifetime) -> usize| {
            lifetimes
                .iter()
                .max_by_key(|lifetime| footprint(lifetime))
                .expect("declared lifetimes")
        };
        let timings = widest(|lifetime| lifetime.timings().len()).timings();
        let scans = widest(|lifetime| lifetime.scans().len()).scans();
        let components = widest(|lifetime| lifetime.components().len()).components();

        let _registry = tracing::subscriber::set_default(tracing_subscriber::registry());
        let span = |case: &str, phase: &str| {
            let span = tracing::info_span!("request");
            if case != wyrd_benchmark::UNLABELLED {
                let mut headers = http::HeaderMap::new();
                for (header, value) in [
                    (wyrd_benchmark::CASE_HEADER, case),
                    (wyrd_benchmark::PHASE_HEADER, phase),
                ] {
                    headers.insert(header, http::HeaderValue::from_str(value).expect("a label"));
                }
                wyrd_benchmark::label_request(&span, &headers);
            }
            span
        };
        for (boundary, outcome, case, phase) in &timings {
            wyrd_benchmark::record_timing(
                &span(case, phase),
                boundary,
                outcome,
                Duration::from_micros(1),
                None,
            );
        }
        for (outcome, case, phase) in &scans {
            wyrd_benchmark::record_scan(&span(case, phase), outcome, Some(1), Some(1));
        }
        let snapshot = wyrd_benchmark::snapshot();
        assert_eq!(snapshot.dropped, 0, "every reachable series is kept");
        assert_eq!(snapshot.invalid_labels, 0);
        assert_eq!(snapshot.series.len(), timings.len());
        assert_eq!(snapshot.scans.len(), scans.len());

        // Components fill the standard metric bound, apart from the timing
        // series their roots also open, which the lifetime's timings count.
        for (boundary, component, case, phase) in components.iter().copied() {
            metrics::histogram!(
                wyrd_benchmark::COMPONENT_SECONDS,
                "boundary" => boundary,
                "component" => component,
                "case" => case,
                "phase" => phase
            )
            .record(1e-6);
        }
        let snapshot = wyrd_benchmark::snapshot();
        assert_eq!(snapshot.dropped, 0, "every reachable component is kept");
        assert_eq!(snapshot.invalid_labels, 0);
        assert_eq!(
            snapshot
                .metrics
                .iter()
                .filter(|metric| metric.name == wyrd_benchmark::COMPONENT_SECONDS)
                .count(),
            components.len()
        );
    }
}
