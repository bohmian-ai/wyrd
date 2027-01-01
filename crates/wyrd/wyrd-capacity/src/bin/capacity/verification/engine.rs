//! The engine cases: the Verifier engine alone in one child process, with no
//! server, SDK, PostgreSQL or Scribe beside it.
//!
//! The child is the `verification-engine` binary built beside the server. It
//! runs a resolved Verifier without requirements through the production
//! engine, from admission until the result is built, over bounded in-memory
//! hosts on a fixed number of worker threads. Each task runs one execution at
//! a time, so a step's `clients` is the executions in progress. This driver
//! only starts windows and reads the child's memory; the child reads its own
//! CPU over the exact interval its tasks shared. So the child's CPU is the
//! engine's and this process's is the driver's. Its executions are neither
//! hosted requests nor durable jobs, and are never compared as them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use tokio::process::Command;
use tokio::time::Instant;
use wyrd_benchmark::{Buckets, Distribution};
use wyrd_capacity::capacity::{binary_identity, elapsed, process_cpu_seconds, release_binary};
use wyrd_capacity::experiment::{
    Criterion, Declaration, Derive, Direction, ExperimentError, Metric, Op, Phase, Reading,
    Repetition, Role, Step, Workload,
};
use wyrd_capacity::profile::{ProfileMode, ProfileNote};
use wyrd_capacity::release_server::{PEAK_SAMPLE_INTERVAL_MS, PeakSampler};

use crate::levels::{Context, Plan};
use crate::verification::driver::ForeignDriver;

/// The experiment, and the family, of the engine cases.
pub const EXPERIMENT: &str = "engine-verify";

/// The prefix of the engine step ids, one per concurrency.
const STEP: &str = "engine-verify-c";

/// Executions in progress each engine step can hold: the routine 1 and 64,
/// and the targeted counts around the engine's worker threads.
const CONCURRENCY: [u64; 5] = [1, 4, 16, 64, 128];

/// The engine process's file name, beside the measured server's.
const BINARY: &str = "verification-engine";

/// The version of the engine workload each record carries.
const VERSION: &str = "engine-empty-1";

/// Nanoseconds per microsecond, the unit engine latencies are read in.
const NANOS_PER_US: f64 = 1e3;

/// Whether the arguments' `--steps` name only engine steps, so the run is an
/// engine experiment.
///
/// # Errors
///
/// Returns the `--steps` value refusal, or a message when engine and hosted
/// steps are named together: they measure different processes.
pub fn selected(arguments: &[String]) -> Result<bool, String> {
    let named = crate::flags::value(arguments, "--steps")?.unwrap_or_default();
    let engine = named
        .split(',')
        .filter(|step| step.trim().starts_with(STEP))
        .count();
    if engine > 0 && engine < named.split(',').count() {
        return Err("engine and hosted steps cannot share one run".to_owned());
    }
    Ok(engine > 0)
}

/// Plans the engine experiment over `base`, whose build gains the engine
/// process's identity.
///
/// # Errors
///
/// Returns a message for an unknown flag, a malformed `--profile`, or an
/// engine process that is not built.
pub fn plan(context: &Context<'_>, mut base: Declaration) -> Result<Plan, String> {
    context.known(&[], &[])?;
    let binary = release_binary()
        .map_err(|error| error.to_string())?
        .with_file_name(BINARY);
    base.build["engine"] = binary_identity(&binary).map_err(|error| {
        format!(
            "{} is not built ({error}); run through mise",
            binary.display()
        )
    })?;
    Ok(Plan {
        workload: Box::new(EngineBench::new(binary, context)?),
        declaration: declare(base),
    })
}

/// The engine declaration over `base`: one step per [`CONCURRENCY`]. Pure: it
/// starts nothing.
pub fn declare(mut base: Declaration) -> Declaration {
    EXPERIMENT.clone_into(&mut base.experiment);
    "How many executions per second does the Verifier engine itself run, what does each take alone, and what does each cost in CPU at 64 in progress, with no server, SDK, queue or storage?".clone_into(&mut base.question);
    base.variables
        .insert("clients".to_owned(), json!(CONCURRENCY));
    for (name, control) in [
        ("workload_version", VERSION),
        (
            "fixture",
            "one resolved Verifier without inputs or requirements, through the production engine: tenant admission, target resolution, authorization, record reservation, capacity, planning, the graph run, result construction and recording; its verdict is inconclusive",
        ),
        (
            "limits",
            "at most 256 executions and 512 unread records in memory at once; one more is a counted refusal; no resource quota on the process",
        ),
        (
            "workload",
            "closed loop: each of `clients` tasks starts its next execution once the last one's verdict was read, all on one shared engine over one shared interval; a task yields its worker after every 64 executions, so every task takes part; executions, seconds and engine CPU cover that interval",
        ),
        (
            "processes",
            "one `verification-engine` process holds the engine, its in-memory hosts and the tasks on 16 worker threads at every concurrency; `server CPU` and memory are that process's, and its memory holds 16 bytes per execution to prove every id distinct; `driver CPU` is this controller's; no server, SDK, PostgreSQL or Scribe takes part",
        ),
    ] {
        base.controls.insert(name.to_owned(), json!(control));
    }
    base.steps = CONCURRENCY
        .map(|clients| {
            Step::measured(
                &format!("{STEP}{clients}"),
                json!({ "clients": clients, "op": "engine", "check": "empty" }),
            )
        })
        .to_vec();
    let steps: Vec<String> = base.steps.iter().map(|step| step.id.clone()).collect();
    let latency = "engine: one execution, from its call until its verdict was read, answered inside the window; bucket bounds of the engine process's histogram";
    base.metrics = vec![
        Metric::cores(),
        Metric::derived(
            "rate",
            "executions/s",
            "engine executions answered inside the window per second of it; not hosted requests or durable jobs",
            Direction::Higher,
            Derive::Rate {
                work: "executions".to_owned(),
                scale: 1.0,
            },
        ),
        Metric::derived(
            "cpu_us_per_execution",
            "µs/execution",
            "engine process CPU per execution answered inside the window",
            Direction::Lower,
            Derive::CpuPer {
                work: "executions".to_owned(),
                scale: 1e6,
            },
        ),
        Metric::raw(
            "executions",
            "executions",
            "engine: executions answered inside the window",
        ),
        Metric::raw(
            "executions_after_window",
            "executions",
            "engine: executions started inside the window and answered after it; never counted as its work",
        ),
        Metric::raw(
            "idle_tasks",
            "tasks",
            "engine: tasks that started no execution inside the window, so fewer than `clients` took part",
        ),
        Metric::raw("elapsed_mean_us", "µs", latency),
        Metric::raw("elapsed_p50_us", "µs", latency),
        Metric::raw("elapsed_p99_us", "µs", latency),
        Metric::raw(
            "errors",
            "errors",
            "engine: executions it refused or failed",
        ),
        Metric::raw(
            "wrong",
            "executions",
            "engine: answers whose verdict was not inconclusive",
        ),
        Metric::raw(
            "repeated",
            "executions",
            "engine: answers that repeated another's execution id",
        ),
        Metric::raw(
            "unrecorded",
            "executions",
            "engine: answered executions its recording was not handed exactly once, counted as the difference of the two totals",
        ),
    ];
    base.criteria = ["errors", "wrong", "repeated", "unrecorded", "idle_tasks"]
        .map(|metric| {
            Criterion::every(
                &format!("no-{}", metric.replace('_', "-")),
                metric,
                &steps,
                Op::Le,
                0.0,
            )
        })
        .into_iter()
        // Zero limits no latency: it only holds each window to the p99
        // sample floor.
        .chain([
            Criterion::every("elapsed-samples", "elapsed_p99_us", &steps, Op::Ge, 0.0)
                .percentile(99),
        ])
        .collect();
    base
}

/// What the engine process executed in one window.
#[derive(Debug, Deserialize)]
struct Executed {
    /// The shared interval's seconds.
    seconds: f64,
    /// CPU seconds the engine process used over it.
    cpu_seconds: f64,
    /// Tasks that started nothing inside it.
    idle: u64,
    /// Executions answered inside the window.
    executions: u64,
    /// Executions answered after it.
    late: u64,
    /// Answers with another verdict than inconclusive.
    wrong: u64,
    /// Answers repeating an execution id.
    repeated: u64,
    /// Executions its recording was handed.
    recorded: u64,
    /// Refused executions by stable code.
    errors: BTreeMap<String, u64>,
    /// The latency histogram's parameters.
    bounds: [u64; 3],
    /// The latency histogram's buckets, nanoseconds.
    latency: Buckets,
}

impl Executed {
    /// The window these executions made, over the interval they shared.
    ///
    /// # Errors
    ///
    /// Returns a workload error for a histogram that cannot be rebuilt.
    fn repetition(self) -> Result<Repetition, ExperimentError> {
        let latency =
            Distribution::restore(self.bounds, &self.latency).map_err(ExperimentError::workload)?;
        let mut repetition = Repetition {
            seconds: self.seconds,
            server_cpu_seconds: Some(self.cpu_seconds),
            processes: vec![BINARY.to_owned()],
            memory_interval_ms: PEAK_SAMPLE_INTERVAL_MS,
            ..Repetition::default()
        };
        if latency.len() != self.executions {
            repetition.invalid.push(format!(
                "{} executions were timed for {} answered",
                latency.len(),
                self.executions
            ));
        }
        let answered = self.executions + self.late;
        for (id, count) in [
            ("executions", self.executions),
            ("executions_after_window", self.late),
            ("idle_tasks", self.idle),
            ("errors", self.errors.values().sum()),
            ("wrong", self.wrong),
            ("repeated", self.repeated),
            ("unrecorded", answered.abs_diff(self.recorded)),
        ] {
            repetition.set(id, Reading::count(count));
        }
        repetition.set("elapsed_mean_us", Reading::mean(&latency, NANOS_PER_US));
        for (id, q) in [("elapsed_p50_us", 0.5), ("elapsed_p99_us", 0.99)] {
            repetition.set(id, Reading::quantile(&latency, q, NANOS_PER_US));
        }
        if !self.errors.is_empty() {
            repetition
                .observations
                .push(format!("refusals by code: {:?}", self.errors));
        }
        Ok(repetition)
    }
}

/// The engine workload: one engine process, from `prepare` until `finish`.
struct EngineBench {
    /// The engine process's binary.
    binary: PathBuf,
    /// The run's `--profile` mode.
    profile: Option<ProfileMode>,
    /// The running engine process.
    process: Option<ForeignDriver>,
}

impl EngineBench {
    /// The workload of `context`'s run over the engine process `binary`,
    /// which starts only in [`Workload::prepare`].
    ///
    /// # Errors
    ///
    /// Returns a message for a malformed `--profile`.
    fn new(binary: PathBuf, context: &Context<'_>) -> Result<Self, String> {
        Ok(Self {
            binary,
            profile: crate::levels::profile(context.arguments)?,
            process: None,
        })
    }
}

#[async_trait]
impl Workload for EngineBench {
    /// Starts the engine process, sampling its allocations under a heap
    /// profile, and waits until it reports its identity.
    ///
    /// # Errors
    ///
    /// Returns a workload error when it does not start.
    async fn prepare(&mut self) -> Result<(), ExperimentError> {
        let heap = self.profile.is_some_and(ProfileMode::heap);
        let clients = usize::try_from(CONCURRENCY.into_iter().max().unwrap_or(0))
            .map_err(ExperimentError::workload)?;
        self.process = Some(
            ForeignDriver::spawn(
                Command::new(&self.binary),
                &json!({ "profile": { "heap": heap } }),
                clients,
            )
            .await?,
        );
        Ok(())
    }

    /// No server takes part.
    fn processes(&self) -> Vec<u32> {
        Vec::new()
    }

    /// The engine process, once it runs.
    fn clients(&self) -> Vec<(Role, u32)> {
        self.process
            .iter()
            .map(|process| (Role::Engine, process.pid))
            .collect()
    }

    /// Saves the engine process's heap capture of `step` when the run
    /// profiles the heap.
    async fn capture_clients(&mut self, step: &str, directory: &Path) -> ProfileNote {
        let mut note = ProfileNote::default();
        if let Some(process) = &mut self.process
            && self.profile.is_some_and(ProfileMode::heap)
        {
            process.keep(Role::Engine, step, directory, &mut note).await;
        }
        note
    }

    /// Runs `step`'s concurrency for `window`; the engine process reports its
    /// own CPU over the interval its tasks shared. A warmup must execute as
    /// correctly as a measured window.
    ///
    /// # Errors
    ///
    /// Returns a workload error for an unprepared workload, an undeclared
    /// concurrency, an engine process that exits, or a warmup with a refused,
    /// wrong, repeated or unrecorded execution.
    async fn measure(
        &mut self,
        step: &Step,
        phase: Phase,
        window: Duration,
    ) -> Result<Repetition, ExperimentError> {
        let process = self
            .process
            .as_mut()
            .ok_or_else(|| ExperimentError::workload("the engine process is not running"))?;
        let clients = step
            .number("clients")
            .and_then(|clients| usize::try_from(clients).ok())
            .ok_or_else(|| {
                ExperimentError::workload(format!("step `{}` declares no concurrency", step.id))
            })?;
        let engine = process.pid;
        let cpu = || process_cpu_seconds(std::process::id());
        let memory = PeakSampler::start(engine);
        let opened = cpu();
        let stop = Instant::now() + window;
        let (executed, stopped) = tokio::join!(
            process.window::<Executed>(clients, window.as_secs_f64(), None),
            async {
                tokio::time::sleep_until(stop).await;
                cpu()
            }
        );
        let mut repetition = executed?.repetition()?;
        repetition.driver_cpu_seconds = elapsed(opened, stopped);
        match memory.finish() {
            Ok(memory) => {
                repetition.peak_memory_bytes = Some(memory.peak);
                repetition.opening_memory_bytes = Some(memory.opening);
            }
            Err(error) => repetition.invalid.push(format!(
                "the engine process's memory is unreadable: {error}"
            )),
        }
        repetition
            .observations
            .push(format!("engine process: {}", process.identity));
        if phase == Phase::Warmup {
            super::run::warmed(repetition)
        } else {
            Ok(repetition)
        }
    }

    /// Stops the engine process.
    ///
    /// # Errors
    ///
    /// Returns a workload error when it exits unsuccessfully.
    async fn finish(&mut self) -> Result<(), ExperimentError> {
        match self.process.take() {
            Some(process) => process.stop().await,
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wyrd_capacity::experiment::{Level, Repetition};

    use super::{EngineBench, Executed, declare, selected};
    use crate::verification::tests::base;

    /// The arguments of a run naming `steps`.
    fn steps(steps: &str) -> Vec<String> {
        ["capacity", "--steps", steps].map(str::to_owned).to_vec()
    }

    /// A window of `executions` timed answers and `recorded` records.
    ///
    /// # Panics
    ///
    /// Panics when the window cannot be read.
    fn window(executions: u64, recorded: u64, errors: serde_json::Value) -> Repetition {
        serde_json::from_value::<Executed>(json!({
            "seconds": 10.25, "cpu_seconds": 41.0, "idle": 0,
            "executions": executions, "late": 2, "wrong": 0, "repeated": 0,
            "recorded": recorded, "errors": errors,
            "bounds": [1, 1_u64 << 42, 3], "latency": [[9_000, 1_500], [40_000, 500]],
        }))
        .expect("the engine process's answer")
        .repetition()
        .expect("its histogram rebuilds")
    }

    /// The engine experiment declares every concurrency in its own units,
    /// judges its integrity and sample floor but no latency, and is chosen
    /// only by engine steps alone.
    ///
    /// # Panics
    ///
    /// Panics when a hosted unit or goal reaches an engine step, or a mixed
    /// selection is accepted.
    #[test]
    fn engine_steps_are_their_own_experiment() {
        let declaration = declare(base(Level::One));
        let ids: Vec<&str> = declaration.steps.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "engine-verify-c1",
                "engine-verify-c4",
                "engine-verify-c16",
                "engine-verify-c64",
                "engine-verify-c128"
            ]
        );
        assert_eq!(declaration.refusals(), Vec::new());
        assert_eq!(
            declaration
                .metric("rate")
                .map(|metric| metric.unit.as_str()),
            Some("executions/s")
        );
        assert!(declaration.metric("verifications").is_none());
        let judged: Vec<&str> = declaration.criteria.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            judged,
            [
                "no-errors",
                "no-wrong",
                "no-repeated",
                "no-unrecorded",
                "no-idle-tasks",
                "elapsed-samples"
            ]
        );
        assert_eq!(selected(&steps("engine-verify-c64")), Ok(true));
        assert_eq!(selected(&steps("direct-verify-c64")), Ok(false));
        assert_eq!(selected(&["capacity".to_owned()]), Ok(false));
        assert!(selected(&steps("engine-verify-c1,direct-verify-c1")).is_err());
    }

    /// A window keeps only executions inside it as work, pools its latency,
    /// and shows an answer its recording never saw and a refusal by code.
    ///
    /// # Panics
    ///
    /// Panics when a count or percentile is not the engine process's.
    #[test]
    fn windows_read_the_engine_process_answer() {
        let clean = window(2_000, 2_002, json!({}));
        assert_eq!(
            (clean.seconds, clean.server_cpu_seconds),
            (10.25, Some(41.0)),
            "the rate and the CPU share the engine's own interval"
        );
        assert_eq!(clean.reading("executions").value, Some(2_000.0));
        assert_eq!(clean.reading("executions_after_window").value, Some(2.0));
        assert_eq!(clean.reading("unrecorded").value, Some(0.0));
        assert_eq!(clean.reading("elapsed_p99_us").samples, Some(2_000));
        assert!(
            clean
                .reading("elapsed_p50_us")
                .value
                .is_some_and(|us| (8.9..9.1).contains(&us))
        );
        assert!(clean.invalid.is_empty());

        let lossy = window(
            2_000,
            2_001,
            json!({ "WYRD_VERIFICATION_429_STAGING_FULL": 3 }),
        );
        assert_eq!(lossy.reading("unrecorded").value, Some(1.0));
        assert_eq!(lossy.reading("errors").value, Some(3.0));
        assert!(lossy.observations[0].contains("WYRD_VERIFICATION_429_STAGING_FULL"));
        assert!(
            !window(1_999, 2_001, json!({})).invalid.is_empty(),
            "an untimed answer invalidates the window"
        );
    }

    /// A case's `--profile` reaches the engine process's own workload, which
    /// samples that process's heap only when the mode asks for it.
    ///
    /// # Panics
    ///
    /// Panics when a mode is lost or changed between the case and its plan.
    #[test]
    fn a_profiled_case_profiles_the_engine_process() {
        for (profile, mode) in crate::sweep::tests::PROFILES {
            let arguments = crate::sweep::tests::planned(
                crate::cases::Category::Verification,
                "engine-verify-c64",
                profile,
            );
            assert_eq!(selected(&arguments), Ok(true));
            let context = crate::levels::Context {
                level: Level::One,
                arguments: &arguments,
                root: std::path::Path::new("."),
            };
            context.known(&[], &[]).expect("the plan accepts it");
            let bench = EngineBench::new("engine".into(), &context).expect("a workload");
            assert_eq!(bench.profile, mode, "{profile:?}");
        }
    }
}
