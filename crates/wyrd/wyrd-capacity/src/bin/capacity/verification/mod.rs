//! The Verification engine's experiments (REQ-015, AC-009), run through
//! `mise run benchmark:l1:verification`.
//!
//! Each reads as the production journey it measures. One release
//! `wyrd-server` starts through the local-development guide (`migrate`,
//! serve, `setup`). One tenant registers an assertion Verifier, a Model, and
//! one Service per application, and each application loads its pulled Service
//! bundle under that Service's own Card-bound key, so every call is the
//! public Rust client's `observe().verify` or `observe().submit` exactly as
//! production makes it. Evidence comes from client timings, the benchmark snapshot, and
//! the OS's readings of the server process.
//!
//! - **`direct-verify`:** direct `verify` of the canonical Verifier (one
//!   Assert and two Agent checks, each Agent running one `code.run` between
//!   two model exchanges with a local provider) through the Rust, Python and
//!   TypeScript SDKs: closed loop at 1 and 64 clients, and paced at
//!   [`PACED_RATE`] verifications/s from [`PACED_CLIENTS`] clients, the one
//!   load every SDK presents the server equally. The server's verification
//!   overhead (arrival until the result is staged, less the Verifier's own
//!   blocks) p99 must be strictly under 0.5 ms at 64 closed-loop Rust
//!   clients, read from the server histogram's bucket, so an unresolved tail
//!   cannot pass. Every repetition must answer with no
//!   refusal and the expected verdict, and reconcile every acknowledged
//!   call's provider exchanges and code output. Diagnostic `direct-verify-model-c1`
//!   and `-c64`, declared only when `--steps` names one, verify a judge
//!   Verifier whose one Agent check calls a local Gateway deployment backed
//!   by a local provider; they share the correctness criteria and are never
//!   judged by the overhead objective.
//! - **`engine-verify`:** the engine alone in its own process, with no
//!   server ([`engine`]).
//! - **[`MIXED`]:** direct and queued single-Assert calls on one server,
//!   the queued ones at a rate a saved solo run fixed ([`reference`]).

mod driver;
pub(crate) mod engine;
mod reconcile;
pub(crate) mod reference;
pub(crate) mod run;
pub(crate) mod shared;

use driver::Language;
pub(crate) mod workload;

use std::collections::BTreeSet;

use serde_json::json;
use wyrd_capacity::capacity::Population;
use wyrd_capacity::experiment::{
    Criterion, Declaration, Derive, Direction, Engine, Metric, Op, Role, Step,
};

use crate::levels::{Context, Plan};

/// Error type of the server and client steps a workload runs.
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Closed-loop client counts of the L1 sweep, one step each.
pub const CLIENTS: [u64; 2] = [1, 64];

/// Diagnostic Rust closed-loop client counts between [`CLIENTS`], declared
/// only when `--steps` names one, so a run can read throughput and CPU per
/// verification against server concurrency as load rises.
pub const SWEEP_CLIENTS: [u64; 3] = [4, 16, 32];

/// The prefix of the Rust closed-loop step ids, one per client count.
const RUST_STEP: &str = "direct-verify-c";

/// The arrival rate, verifications per second, every language's paced
/// diagnostic step offers through [`PACED_CLIENTS`] clients, so the server
/// sees the same load whichever SDK calls it; below every population's
/// closed-loop capacity on the reference host.
pub const PACED_RATE: u64 = 3_000;

/// The clients a paced step spreads [`PACED_RATE`] across, each calling at
/// its own fixed slots.
pub const PACED_CLIENTS: u64 = 64;

/// The prefix of the diagnostic model step ids, one per [`CLIENTS`] count.
pub const MODEL_STEP: &str = "direct-verify-model-c";

/// The prefix of the single-Assert direct step ids, before any language and
/// the rate.
const ASSERT_STEP: &str = "direct-verify-assert";

/// Single-Assert arrivals per second each SDK can be offered from
/// [`PACED_CLIENTS`] clients: the target rate with one below and one above.
pub const ASSERT_RATES: [u64; 3] = [2_000, 3_000, 4_000];

/// The queued depths, executions kept outstanding, a single-Assert step can
/// hold: the reference depth with one below and one above.
pub const QUEUED_DEPTHS: [u64; 3] = [32, 64, 128];

/// The depth of the queued canonical step.
const QUEUED_AGENT_DEPTH: u64 = 64;

/// The step that runs direct and queued single-Assert calls on one server.
pub const MIXED: &str = "mixed-verify-assert-r3000";

/// The flag that names the saved queue reference a [`MIXED`] run submits by.
pub const REFERENCE_FLAG: &str = "--queue-reference";

/// Strict goal for a direct call's client p99s, from its invocation and from
/// its due slot, milliseconds; equality misses.
pub const CLIENT_GOAL_MS: f64 = 2.0;

/// The version of the single-Assert workload each record carries, so its
/// results are never compared with Agent work.
pub const ASSERT_VERSION: &str = "assert-1";

/// The version of the L1 canonical workload each record carries, so an
/// Assert-only record is never read as a comparable canonical baseline.
pub const CANONICAL_VERSION: &str = "canonical-1";

/// The client count the strict overhead objective applies at.
pub const OBJECTIVE_CLIENTS: u64 = 64;

/// Strict server-overhead p99 objective, milliseconds; equality misses.
pub const OVERHEAD_LIMIT_MS: f64 = 0.5;

/// Each direct execution phase the server times beside
/// `verification.direct`, as the metric id segment it fills and its
/// benchmark timing boundary. `outside` is the execution's time outside
/// every phase, and `outside_before`, `outside_between` and `outside_after`
/// split it into the time before the first phase (arrival, middleware,
/// decode), the gaps between phases, and the time after the last phase
/// (result construction and teardown).
pub const PHASE_TIMINGS: [(&str, &str); 10] = [
    ("admit", "verification.direct.admit"),
    ("load", "verification.direct.load"),
    ("setup", "verification.direct.setup"),
    ("prepare", "verification.direct.prepare"),
    ("engine", "verification.direct.engine"),
    ("stage", "verification.direct.stage"),
    ("outside", "verification.direct.outside"),
    ("outside_before", "verification.direct.outside.before"),
    ("outside_between", "verification.direct.outside.between"),
    ("outside_after", "verification.direct.outside.after"),
];

/// The overhead thresholds each L1 repetition counts executions over, as
/// the metric id and nanoseconds.
pub const OVERHEAD_TAILS: [(&str, u64); 4] = [
    ("overhead_over_500us", 500_000),
    ("overhead_over_1ms", 1_000_000),
    ("overhead_over_5ms", 5_000_000),
    ("overhead_over_10ms", 10_000_000),
];

/// Plans the Verification experiment: refuses unknown
/// flags, declares it, and prepares the workload, which starts the server
/// only once the run admits it and, under `--profile`, the drivers of the
/// languages its selected steps use. A [`MIXED`] run submits at the rate the
/// queue reference its [`REFERENCE_FLAG`] names fixed, which its record
/// carries.
///
/// # Errors
///
/// Returns a message for an unknown flag, an invalid rate, a malformed
/// `--profile`, or a mixed run without a matching queue reference.
pub fn plan(context: &Context<'_>, base: Declaration) -> std::result::Result<Plan, String> {
    if engine::selected(context.arguments)? {
        return engine::plan(context, base);
    }
    let (declaration, bench) = hosted(context, base)?;
    Ok(Plan {
        declaration,
        workload: Box::new(bench),
    })
}

/// The declaration and workload of a run through the server, as [`plan`]
/// plans it.
///
/// # Errors
///
/// Returns what [`plan`] does.
fn hosted(
    context: &Context<'_>,
    base: Declaration,
) -> std::result::Result<(Declaration, run::Bench), String> {
    let mixed = named(context.arguments, MIXED)?;
    let valued: &[&str] = if mixed { &[REFERENCE_FLAG] } else { &[] };
    context.known(valued, &[])?;
    let mut declaration = declare(context.arguments, base)?;
    if mixed {
        let path = crate::flags::value(context.arguments, REFERENCE_FLAG)?.ok_or_else(|| {
            format!(
                "`{MIXED}` needs {REFERENCE_FLAG}: its queued rate is half a saved `{}` rate",
                reference::SOLO
            )
        })?;
        let reference = reference::named(path.as_ref(), &declaration)?;
        offer(&mut declaration, &reference);
    }
    let languages = languages(&declaration, context.arguments)?;
    let logs = context.output(Engine::Verification, &declaration.experiment);
    let checked = |check| {
        declaration
            .steps
            .iter()
            .any(|step| step.text("check") == Some(check))
    };
    let bound = workload::Bound {
        judge: checked("model"),
        single: checked("assert"),
    };
    let bench = run::Bench::new(
        logs,
        bound,
        crate::levels::profile(context.arguments)?,
        languages,
    );
    Ok((declaration, bench))
}

/// Whether `--steps` names `id`.
///
/// # Errors
///
/// Returns the `--steps` value refusal.
fn named(arguments: &[String], id: &str) -> std::result::Result<bool, String> {
    Ok(crate::flags::value(arguments, "--steps")?
        .is_some_and(|steps| steps.split(',').any(|step| step.trim() == id)))
}

/// Paces `declaration`'s mixed step at the rate `reference` fixed, and
/// records where that rate came from.
fn offer(declaration: &mut Declaration, reference: &reference::Reference) {
    for step in &mut declaration.steps {
        if step.id == MIXED {
            step.params
                .insert("submit_rate".to_owned(), json!(reference.submit_rate()));
        }
    }
    declaration
        .controls
        .insert("queue_reference".to_owned(), reference.control());
}

/// The client languages of the steps a run of `arguments` measures: those
/// `--steps` names, or every declared one.
///
/// # Errors
///
/// Returns the `--steps` value refusal, or a step whose language no driver
/// serves.
fn languages(
    declaration: &Declaration,
    arguments: &[String],
) -> std::result::Result<BTreeSet<Language>, String> {
    let all = crate::flags::value(arguments, "--steps")?.is_none();
    let mut languages = BTreeSet::new();
    for step in &declaration.steps {
        if all || named(arguments, &step.id)? {
            languages.insert(Language::of(step).map_err(|error| error.to_string())?);
        }
    }
    Ok(languages)
}

/// The Verification declaration over `base` of the steps `arguments`
/// (program name first) name: the engine's own when they name engine steps
/// ([`engine::selected`]). It starts nothing and reads only the server's
/// verification limits from the environment.
///
/// # Errors
///
/// Returns a message for an unusable `--steps`, engine and hosted steps
/// named together, or a limit variable that is not a whole number.
pub fn declare(
    arguments: &[String],
    base: Declaration,
) -> std::result::Result<Declaration, String> {
    if engine::selected(arguments)? {
        return Ok(engine::declare(base));
    }
    let mut declaration = direct(
        base,
        models(arguments)?,
        &sweeps(arguments)?,
        asserts(arguments)?,
        queues(arguments)?,
        named(arguments, MIXED)?,
    );
    // Saved records compare by this control, so its text stays as written.
    let fixture = format!(
        "one tenant: canonical Verifier `{}` of one Assert and two Agent checks over one 2 KiB `context` slot, all three eligible at once; each Agent, routed through local Gateway deployment `{}` with `code.run` granted by tenant Role `bench_code`, makes one model exchange that asks for one `code.run` of a fixed program reading `/inputs/context.json`, then a second whose cited Verdict carries that output as data, so a verification is four governed provider exchanges and two `code.run` operations; the loopback provider answers each conversation from its own messages and keeps a bounded per-arrival ledger the driver reconciles; a Model and one Service per application with its own Card-bound family runtime key; every odd arrival answers the Assert wrong, so both verdicts stay in every window; L2 keeps the Assert-only Verifier",
        workload::CANONICAL_VERIFIER,
        workload::JUDGE_DEPLOYMENT
    );
    declaration
        .controls
        .insert("fixture".to_owned(), json!(fixture));
    let read_env_u64 = |name: &str, default: u64| -> std::result::Result<u64, String> {
        match std::env::var(name) {
            Ok(value) => value
                .parse::<u64>()
                .map_err(|error| format!("reading {name}={value:?}: {error}")),
            Err(std::env::VarError::NotPresent) => Ok(default),
            Err(error) => Err(format!("reading {name}: {error}")),
        }
    };
    let monty_min_workers = read_env_u64("WYRD_VERIFICATION_MONTY_MIN_WORKERS", 1)?;
    let monty_memory_mib = read_env_u64("WYRD_VERIFICATION_MONTY_MEMORY_MIB", 256)?;
    let code_timeout_ms = read_env_u64("WYRD_VERIFICATION_CODE_TIMEOUT_MS", 10_000)?;
    declaration.controls.insert(
        "limits".to_owned(),
        json!(format!(
            "server defaults on the whole host; no resource quota; verification: {monty_min_workers} prewarmed Python workers, {monty_memory_mib} MiB Python budget per operation, {code_timeout_ms} ms per code operation; at most 256 direct executions and 64 queued executions run at once; Python sessions wait fairly per tenant for shared process memory and reuse reset workers; workspaces charge shared process memory and scratch; an Agent check holds one workspace for its invocation, and a refused workspace or operation is a counted refusal, never a pool resize",
        )),
    );
    Ok(declaration)
}

/// The metrics every step reads for direct `verify` and its work.
fn work_metrics() -> Vec<Metric> {
    vec![
        Metric::cores(),
        Metric::derived(
            "rate",
            "verifications/s",
            "acknowledged verifications per wall second of the window",
            Direction::Higher,
            Derive::Rate {
                work: "verifications".to_owned(),
                scale: 1.0,
            },
        ),
        Metric::raw(
            "verifications",
            "verifications",
            "acknowledged direct and background calls in the window",
        ),
        Metric::raw(
            "errors",
            "errors",
            "refused calls outside a declared overload admission refusal",
        ),
        Metric::derived(
            "verifications_per_s_per_vcpu",
            "verifications/s/vCPU",
            "(W/T)/P: acknowledged verifications per wall second per provisioned vCPU",
            Direction::Higher,
            Derive::PerVcpu {
                work: "verifications".to_owned(),
                scale: 1.0,
            },
        ),
        Metric::derived(
            "verifications_per_cpu_s",
            "verifications/cpu-s",
            "W/C: acknowledged verifications per server CPU-second used",
            Direction::Higher,
            Derive::PerCpu {
                work: "verifications".to_owned(),
                scale: 1.0,
            },
        ),
        Metric::derived(
            "cpu_us_per_verification",
            "µs/verification",
            "server CPU per acknowledged verification",
            Direction::Lower,
            Derive::CpuPer {
                work: "verifications".to_owned(),
                scale: 1e6,
            },
        ),
        Metric::raw(
            "worker_cpu_seconds",
            "s",
            "user plus system CPU seconds of the server's Python worker children inside the measured window, including workers started or exited in it; apart from server CPU, which stays the server process's own, and from client and provider CPU",
        ),
        Metric::raw(
            "worker_peak_memory_bytes",
            "bytes",
            "sampled peak of the server's Python worker children's summed resident memory from the window's open until its calls drained; apart from server memory",
        ),
        Metric::raw(
            "worker_spawns",
            "workers",
            "Python worker processes the server started inside the measured window",
        ),
        Metric::raw(
            "worker_resets",
            "workers",
            "Python worker sessions reset for reuse inside the measured window",
        ),
        Metric::raw(
            "worker_reaps",
            "workers",
            "exited Python worker processes the server reaped inside the measured window",
        ),
    ]
}

/// The metrics only the queued steps fill.
fn queued_metrics() -> Vec<Metric> {
    let commit = "server: per queued execution, its admission commit being sent until its winning completion was observed committed (`verification.queued.committed`), both on the server process's one monotonic clock, drain included; nearest-rank bucket bounds of the server's timing histograms";
    let wait = "server: claimable until claimed (`wyrd_verification_queue_wait_seconds`), drain included; bucket bounds";
    ["commit_p50_ms", "commit_p95_ms", "commit_p99_ms"]
        .map(|id| Metric::raw(id, "ms", commit))
        .into_iter()
        .chain(["queue_wait_p50_ms", "queue_wait_p99_ms"].map(|id| Metric::raw(id, "ms", wait)))
        .chain([
            Metric::raw(
                "outstanding_depth",
                "executions",
                "server: the time-averaged executions outstanding, the time every admitted execution was held between the window's two snapshots over the seconds between them, those still uncommitted at its end included; below the step's depth, the refill could not keep up",
            ),
            Metric::raw(
                "driver_headroom",
                "share",
                "driver: the share of its CPU budget left unused over the window; a saturated driver makes the case INVALID",
            ),
            Metric::raw(
                "verifications_after_window",
                "verifications",
                "executions accepted in the window whose completion committed in its drain; never counted as its work",
            ),
            Metric::raw(
                "drain_seconds",
                "s",
                "load stopping until the queue and outboxes were empty",
            ),
        ])
        .collect()
}

/// The metrics only the mixed step fills: its queued stream's own counts,
/// apart from the direct calls `verifications` counts.
fn mixed_metrics() -> Vec<Metric> {
    let trend = "least-squares slope of 19 or more evenly spaced reads inside the window, as the three-standard-error bounds of its share of the work offered a second; the drain never changes it";
    let rising = "1 when the whole growth interval is above zero, however small: the rate is not sustained; 0 when none of it is; an interval across zero cannot tell, reads as 0 to 1 and leaves the rate unproven";
    [
        ("queued_verifications", "verifications", "server: queued completions committed inside the window; never added to the direct `verifications`"),
        ("queued_after_window", "verifications", "server: queued executions of the window whose completion committed in its drain"),
        ("queued_scheduled", "submissions", "client: queued submissions due inside the window at the reference's rate"),
        ("queued_admitted", "submissions", "client: queued submissions whose durable admission returned"),
        ("queued_unsent", "submissions", "client: queued submissions due inside the window and not started before it ended, held by a full depth or dispatched too late; any makes the case INVALID"),
        ("queued_errors", "submissions", "client: refused queued submissions, also in `errors`"),
        ("queued_outstanding", "executions", "queued executions whose admission returned before the window ended, less those committed by then; admissions that returned in the drain are left out"),
        ("queued_opening", "executions", "server: queued items outstanding when the window opened; any makes the case INVALID"),
        ("queued_seconds", "s", "server: seconds between the two snapshots `queued_verifications` was counted between"),
        ("queued_rate", "verifications/s", "server: `queued_verifications` over `queued_seconds`"),
        ("queued_lateness_p99_ms", "ms", "client: p99 from each queued submission's due slot until its public `submit` started, waits for a full depth or a delayed task included; over 5 ms makes the case INVALID"),
        ("submit_p99_ms", "ms", "client: p99 of the public `submit` until its durable admission returned"),
        ("job_backlog_growth", "share", trend),
        ("job_backlog_rising", "share", rising),
        ("job_backlog_peak", "executions", "the most queued submissions due and not yet committed at any read, those held back included"),
        ("scribe_backlog_growth", "share", trend),
        ("scribe_backlog_rising", "share", rising),
        ("scribe_backlog_peak", "records", "server: the most records pending in Scribe's outbox at any read"),
    ]
    .map(|(id, unit, boundary)| Metric::raw(id, unit, boundary))
    .to_vec()
}

/// The server percentiles of direct `verify` at `scope`, and the client
/// percentiles, of the boundary `client` describes, beside them.
fn latency_metrics(scope: &str, client: &str) -> Vec<Metric> {
    let server = format!(
        "server: a direct execution's start until its result is ready (`verification.direct`, outcome `completed`), {scope}; nearest-rank bucket bounds of the server's timing histograms"
    );
    let client = format!("{client}, {scope}");
    ["p50_ms", "p95_ms", "p99_ms"]
        .into_iter()
        .map(|id| Metric::raw(id, "ms", &server))
        .chain(
            ["client_p50_ms", "client_p95_ms", "client_p99_ms"]
                .into_iter()
                .map(|id| Metric::raw(id, "ms", &client)),
        )
        .collect()
}

/// Whether `--steps` names a [`MODEL_STEP`], so L1 declares the model steps.
///
/// # Errors
///
/// Returns the `--steps` value refusal.
fn models(arguments: &[String]) -> std::result::Result<bool, String> {
    Ok(
        crate::flags::value(arguments, "--steps")?.is_some_and(|steps| {
            steps
                .split(',')
                .any(|step| step.trim().starts_with(MODEL_STEP))
        }),
    )
}

/// The [`SWEEP_CLIENTS`] counts `--steps` names as Rust closed-loop steps.
///
/// # Errors
///
/// Returns the `--steps` value refusal.
fn sweeps(arguments: &[String]) -> std::result::Result<Vec<u64>, String> {
    let named = crate::flags::value(arguments, "--steps")?.unwrap_or_default();
    Ok(SWEEP_CLIENTS
        .into_iter()
        .filter(|clients| {
            named
                .split(',')
                .any(|step| step.trim() == format!("{RUST_STEP}{clients}"))
        })
        .collect())
}

/// The queued steps `--steps` names: the single Assert at each of
/// [`QUEUED_DEPTHS`] and the canonical Verifier at [`QUEUED_AGENT_DEPTH`].
///
/// # Errors
///
/// Returns the `--steps` value refusal.
fn queues(arguments: &[String]) -> std::result::Result<Vec<Step>, String> {
    let named = crate::flags::value(arguments, "--steps")?.unwrap_or_default();
    Ok(QUEUED_DEPTHS
        .map(|depth| ("assert", format!("queued-verify-assert-d{depth}"), depth))
        .into_iter()
        .chain([(
            "canonical",
            format!("queued-verify-d{QUEUED_AGENT_DEPTH}"),
            QUEUED_AGENT_DEPTH,
        )])
        .map(|(check, id, depth)| {
            Step::measured(
                &id,
                json!({ "depth": depth, "op": "submit", "check": check, "language": Language::Rust.name() }),
            )
        })
        .filter(|step| named.split(',').any(|name| name.trim() == step.id))
        .collect())
}

/// The single-Assert steps `--steps` names, of every SDK at each of
/// [`ASSERT_RATES`].
///
/// # Errors
///
/// Returns the `--steps` value refusal.
fn asserts(arguments: &[String]) -> std::result::Result<Vec<Step>, String> {
    let named = crate::flags::value(arguments, "--steps")?.unwrap_or_default();
    Ok(Language::ALL
        .into_iter()
        .flat_map(|language| {
            let prefix = match language {
                Language::Rust => ASSERT_STEP.to_owned(),
                other => format!("{ASSERT_STEP}-{}", other.name()),
            };
            ASSERT_RATES.map(|rate| {
                Step::measured(
                    &format!("{prefix}-r{rate}"),
                    json!({ "clients": PACED_CLIENTS, "op": "verify", "check": "assert", "language": language.name(), "rate": rate }),
                )
            })
        })
        .filter(|step| named.split(',').any(|name| name.trim() == step.id))
        .collect())
}

/// The L1 declaration: closed-loop direct `verify` at each of [`CLIENTS`],
/// with `model` the diagnostic model steps at the same counts, the Rust
/// diagnostic closed-loop steps at each of `sweep` in client order, the
/// named single-Assert steps `asserts` and queued steps `queues`, and the
/// [`MIXED`] step when `mixed`, whose submission rate [`offer`] sets.
fn direct(
    mut base: Declaration,
    model: bool,
    sweep: &[u64],
    asserts: Vec<Step>,
    queues: Vec<Step>,
    mixed: bool,
) -> Declaration {
    let populations: Vec<(Language, u64, Option<u64>, String)> = Language::ALL
        .iter()
        .flat_map(|language| {
            let prefix = match language {
                Language::Rust => String::from("direct-verify"),
                other => format!("direct-verify-{}", other.name()),
            };
            let mut closed = CLIENTS.to_vec();
            if *language == Language::Rust {
                closed.extend_from_slice(sweep);
                closed.sort_unstable();
            }
            closed
                .into_iter()
                .map(move |clients| (clients, None))
                .chain([(PACED_CLIENTS, Some(PACED_RATE))])
                .map(move |(clients, rate)| {
                    let id = match rate {
                        None => format!("{prefix}-c{clients}"),
                        Some(rate) => format!("{prefix}-r{rate}"),
                    };
                    (*language, clients, rate, id)
                })
        })
        .collect();
    let steps: Vec<String> = populations.iter().map(|(_, _, _, id)| id.clone()).collect();
    base.experiment = String::from("direct-verify");
    base.question = String::from(
        "Does direct `observe().verify` keep the server's verification overhead p99 strictly under 0.5 ms at 64 closed-loop clients, answering every call with the expected verdict, and what does each verification cost the server per CPU-second at 1 and 64 clients?",
    );
    base.variables.insert("clients".to_owned(), json!(CLIENTS));
    base.variables.insert(
        "languages".to_owned(),
        json!(Language::ALL.map(Language::name)),
    );
    base.controls.insert(
        "processes".to_owned(),
        json!("rust: the clients are bounded async tasks in this controller, which also hosts the local provider on its own runtime; python: one child process calling the `wyrd` package's synchronous `observe.verify` from prestarted threads, one per client; typescript: one child Node process awaiting the `wyrd-ai` package's `observe.verify` in bounded Promise loops, one per client. Each child loads every application's pulled bundle and starts its workers before its first window, and times every call with its own language clock; client CPU and memory are the client process's, and only the Rust client's include the controller and provider"),
    );
    base.controls.insert(
        "workload".to_owned(),
        json!("closed-loop public-client `observe().verify` (direct mode) of the canonical Verifier, one application per client, each sending its next call once the last answers; the client time starts immediately before `verify` and stops when its decoded result returns, with Run and context preparation before it; a second client sample continues until the returned result's compact fields are materialized, and result checks and details reads come after both"),
    );
    base.controls
        .insert("workload_version".to_owned(), json!(CANONICAL_VERSION));
    base.controls.insert(
        "paced".to_owned(),
        json!(format!("diagnostic `-r{PACED_RATE}` steps offer {PACED_RATE} verifications/s from {PACED_CLIENTS} clients in every language: client i's k-th call is due at (i / {PACED_CLIENTS} + k) x {PACED_CLIENTS} / {PACED_RATE} s after the window opens and waits for it, so every SDK presents the server the same arrival rate; a call starts late when its client is still busy, and calls never sent by the window end are missed. Closed-loop `-c` steps hold the client count, not the server load: a client that spends longer in its own SDK keeps fewer executions on the server, so their server readings compare only within a language")),
    );
    base.controls.insert(
        "compare".to_owned(),
        json!({
            "by": "language",
            "metrics": [
                "rate",
                "server_concurrency",
                "overhead_p99_ms",
                "p50_ms",
                "p99_ms",
                "client_p50_ms",
                "client_p99_ms",
            ],
            "notes": {
                "clients=1": "One client, one call at a time: the cost of a call with no load. Compare languages here.",
                "clients=64": "64 clients calling back to back: the server is past saturation, and each language keeps a different number of executions on it (server_concurrency). This shows how the server degrades under overload. Do not compare languages here.",
                format!("clients={PACED_CLIENTS} rate={PACED_RATE}"): format!("{PACED_RATE} verifications/s from every language: the same server load. Compare languages here: server overhead should match, and client latency less server latency is the SDK and transport cost."),
            },
        }),
    );
    base.steps = populations
        .iter()
        .map(|(language, clients, rate, id)| {
            let mut params = json!({ "clients": clients, "op": "verify", "check": "canonical", "language": language.name() });
            if let Some(rate) = rate {
                params["rate"] = json!(rate);
            }
            Step::measured(id, params)
        })
        .collect();
    let mut correct = steps.clone();
    if model {
        for clients in CLIENTS {
            let id = format!("{MODEL_STEP}{clients}");
            base.steps.push(Step::measured(
                &id,
                json!({ "clients": clients, "op": "verify", "check": "model" }),
            ));
            correct.push(id);
        }
        base.controls.insert(
            "model".to_owned(),
            json!(format!("diagnostic model steps: `{}` has one Agent check routed through local Gateway deployment `{}` for one iteration; the deployment calls a loopback plaintext HTTP/1.1 OpenAI-compatible provider in the driver process that answers every call at once with a passing Verdict citing slot `{}` and fixed usage (11 prompt, 4 completion tokens); unexercised: TLS, provider authentication, retries, fallbacks, streaming, tool calls, and remote provider latency, none of which is measured or zero", workload::JUDGE_VERIFIER, workload::JUDGE_DEPLOYMENT, workload::JUDGE_SLOT)),
        );
    }
    let mixes: Vec<String> = mixed.then(|| MIXED.to_owned()).into_iter().collect();
    let paced: Vec<String> = asserts
        .iter()
        .map(|step| step.id.clone())
        .chain(mixes.iter().cloned())
        .collect();
    correct.extend(paced.iter().cloned());
    let mut queued: Vec<String> = queues.iter().map(|step| step.id.clone()).collect();
    let answered: Vec<String> = correct.iter().chain(&queued).cloned().collect();
    queued.extend(mixes.iter().cloned());
    let conversed: Vec<String> = queues
        .iter()
        .filter(|step| step.text("check") == Some("canonical"))
        .map(|step| step.id.clone())
        .chain(steps.iter().cloned())
        .collect();
    base.steps.extend(asserts);
    base.steps.extend(queues);
    if mixed {
        base.steps.push(Step::measured(
            MIXED,
            json!({ "clients": PACED_CLIENTS, "rate": PACED_RATE, "op": "mixed", "check": "assert", "language": Language::Rust.name(), "depth": QUEUED_AGENT_DEPTH }),
        ));
        base.controls.insert(
            "mixed".to_owned(),
            json!(format!("`{MIXED}` offers the direct single-Assert arrivals of `{ASSERT_STEP}-r{PACED_RATE}` and, on the same server over the same window, queued submissions of the same Verifier at a fixed rate with at most {QUEUED_AGENT_DEPTH} outstanding; `verifications` and every client and direct server reading are the direct calls', `queued_*`, `commit_*` and `queue_wait_*` the queued stream's; server CPU and memory are both streams' together, so CPU per verification holds the queued work too; compare the direct readings with that step alone")),
        );
    }
    if base
        .steps
        .iter()
        .any(|step| step.text("check") == Some("assert"))
    {
        base.controls
            .insert("workload_version".to_owned(), json!(ASSERT_VERSION));
        base.controls.insert(
            "assert".to_owned(),
            json!(format!("single-Assert steps: `{}` has one `equals` check of one 2 KiB `context` slot, passing on even arrivals and failing on odd ones; it calls no provider and runs no code", workload::SINGLE_VERIFIER)),
        );
    }
    base.metrics = work_metrics();
    if !queued.is_empty() {
        base.controls.insert(
            "queued".to_owned(),
            json!("queued steps keep `depth` executions outstanding through the public Rust client's `observe().submit`, spread over the applications, and submit another only once the server credits a durable completion, read as one count by long poll and never per execution; a completion counts in the window its commit was observed in, on the server's clock"),
        );
        base.metrics.extend(queued_metrics());
    }
    if mixed {
        base.metrics.extend(mixed_metrics());
    }
    base.metrics.extend(latency_metrics(
        "every acknowledged call",
        "client: end-to-end client–server–client call-return latency, from immediately before the public `verify` until its decoded result returns, with all elapsed work in between (SDK serialization, transport, server, provider, sandbox, pool and host waits, decoding) and never reduced by any phase; a total with no target; on a queued step, the public `submit` until its durable admission returned",
    ));
    base.metrics.extend(
        ["client_ready_p50_ms", "client_ready_p95_ms", "client_ready_p99_ms"].map(|id| {
            Metric::raw(
                id,
                "ms",
                "client: end-to-end result-ready latency, from the same start until the verdict and every requirement's outcome, citations, and data are materialized from the returned view, so deferred conversion is included and judgment is not; a total, every acknowledged call; its p99 has a goal on the single-Assert steps only",
            )
        }),
    );
    base.metrics.extend(run::MATERIALIZE_STATS.map(|(id, _)| {
        Metric::raw(
            id,
            "ms",
            "client diagnostic: per acknowledged call, its result-ready sample less its own call-return sample on the same language clock, the deferred verdict and requirement conversion after `verify` returned; computed per call before the percentile, never from the totals' percentiles",
        )
    }));
    base.metrics.extend([
        Metric::raw(
            "scheduled_ready_p99_ms",
            "ms",
            "client: paced steps: end-to-end p99 from each acknowledged call's due slot until its result is materialized, so a late start counts against it; calls answered after the window included",
        ),
        Metric::raw(
            "server_http_p99_ms",
            "ms",
            "server: `wyrd_http_request_duration_seconds` of the answered `verify` requests, from the outermost middleware's arrival until the encoded response is handed off: authorization, decode, execution, evidence staging and encoding",
        ),
        Metric::raw(
            "agent_overhead_p99_ms",
            "ms",
            "server: canonical steps: per execution, `verification.direct` elapsed less the union of its model and tool intervals, overlaps between its two Agents counted once; the whole elapsed time is `p99_ms`",
        ),
        Metric::raw(
            "client_cpu_seconds",
            "s",
            "client: user plus system CPU seconds of the process making the step's calls over the measured window; for Rust it is this controller, including the local provider",
        ),
        Metric::raw(
            "client_peak_memory_bytes",
            "bytes",
            "client: sampled peak resident memory of the process making the step's calls from the window's open until its calls drained",
        ),
        Metric::raw(
            "wrong",
            "verifications",
            "direct results whose verdict, requirement outcomes, citations, or Agent data were not the expected ones",
        ),
        Metric::raw(
            "unreconciled",
            "problems",
            "canonical steps: acknowledged calls without exactly one `code.run` turn and one own-output final turn per Agent in the provider ledger, mismatched final turns, conversations nobody acknowledged in an error-free window, and a ledger overflow; inapplicable elsewhere. Every acknowledged execution's retained verdict, input, and detail is read back after the last window, and a shortfall makes the case INVALID",
        ),
        Metric::raw(
            "lost_writes",
            "writes",
            "server: `outbox_events_lost_total{outbox=\"scribe\"}` added over the window and its drain, every reason including shed audit decisions",
        ),
        Metric::raw(
            "overhead_p99_ms",
            "ms",
            "server: per execution, `verification.direct` elapsed less the union of its own Verifier blocks; nearest-rank bucket bounds of the server's timing histograms",
        ),
        Metric::raw(
            "overhead_mean_ms",
            "ms",
            "server: exact mean of the per-execution residuals",
        ),
        Metric::raw(
            "server_concurrency",
            "executions",
            "server: the time-averaged count of direct executions in progress over the window, the completed executions' summed `verification.direct` elapsed time over the window's seconds (Little's law; executions draining after the window add their whole time); the load the server actually carried, which a closed-loop step's client count does not fix",
        ),
        Metric::raw(
            "arrivals_late",
            "arrivals",
            "client, paced steps: calls that started more than 5 ms behind their due slot, measured immediately before the public `verify`; diagnostic, the send-lateness p99 judges",
        ),
        Metric::raw(
            "arrivals_late_first_ms",
            "ms",
            "client, paced steps: the due time, after the window opened, of the first call that started more than 5 ms late; missing when none did",
        ),
        Metric::raw(
            "arrivals_late_last_ms",
            "ms",
            "client, paced steps: the due time, after the window opened, of the last call that started more than 5 ms late; missing when none did",
        ),
        Metric::raw(
            "arrivals_wake_p99_us",
            "µs",
            "client, paced steps: p99 of how late each caller woke after its due slot, before preparing its call; start lateness well above it is the caller's own preparation",
        ),
        Metric::raw(
            "driver_gc_collections",
            "collections",
            "client, Python steps: garbage collections the driver's interpreter ran during the window (`gc.callbacks`); missing for a driver that reports none",
        ),
        Metric::raw(
            "driver_gc_max_ms",
            "ms",
            "client, Python steps: the longest garbage collection the driver's interpreter ran during the window",
        ),
        Metric::raw(
            "arrivals_late_in_gc",
            "arrivals",
            "client, paced Python steps: late calls whose wait, from due slot to start, overlapped a garbage collection; equal to `arrivals_late` when collections explain every late start",
        ),
        Metric::raw(
            "overhead_max_ms",
            "ms",
            "server: the largest per-execution residual; its histogram bucket's bounds",
        ),
        Metric::raw(
            "verifier_p99_ms",
            "ms",
            "server: the union of an execution's own Verifier blocks; nearest-rank bucket bounds of the server's timing histograms",
        ),
        Metric::raw(
            "verifier_mean_ms",
            "ms",
            "server: exact mean of the Verifier block unions",
        ),
        Metric::raw(
            "server_failures",
            "verifications",
            "server: `verification.direct` timings whose outcome is not `completed`, counted in their own outcome series and never judged",
        ),
    ]);
    base.metrics.extend(OVERHEAD_TAILS.iter().map(|(id, nanos)| {
        Metric::raw(
            id,
            "verifications",
            &format!(
                "server: executions whose residual exceeds {} ms, bounded by the one histogram bucket that straddles it",
                *nanos as f64 / 1e6
            ),
        )
    }));
    for (phase, boundary) in PHASE_TIMINGS {
        for (statistic, what) in [("p99", "nearest-rank p99"), ("max", "largest value")] {
            base.metrics.push(Metric::raw(
                &format!("phase_{phase}_{statistic}_ms"),
                "ms",
                &format!(
                    "server diagnostic: the {what} of each execution's `{boundary}` time, its histogram bucket's bounds; phases overlap (engine holds prepare) and are never summed"
                ),
            ));
        }
    }
    for language in driver::Language::ALL {
        base.metrics.extend(Population::root_metrics(
            language.role(),
            run::client_roots(language),
        ));
    }
    base.metrics.extend(Population::response_byte_metrics(
        Role::Driver,
        run::HTTP_ROOT,
    ));
    base.metrics
        .extend(Population::root_metrics(Role::Driver, &run::FIXTURE_ROOTS));
    for phase in run::GATEWAY_PHASES {
        base.metrics.extend(Metric::diagnostic(
            &format!("gateway.phase.{phase}"),
            &format!("server: `wyrd_gateway_phase_duration_seconds{{phase={phase}}}` of an Agent's in-process model calls, measured window; nested in the Verifier block and never summed"),
        ));
    }
    for wait in crate::gateway::run::WAITS {
        base.metrics.extend(Metric::diagnostic(
            &format!("gateway.wait.{wait}"),
            &format!("server: `wyrd_gateway_wait_seconds{{wait={wait}}}` of an Agent's in-process model calls, measured window; overlaps the phases and is never summed"),
        ));
    }
    for (observation, boundary, _) in run::ENVELOPES {
        base.metrics.extend(Metric::diagnostic(
            observation,
            &format!("server: per completed direct execution, the union of its `{boundary}` intervals, measured window; inclusive (a tool call holds its sandbox operation, a model call its Gateway phases and provider waits), nested in the engine and the Verifier blocks, overlapping across concurrent Agents, and never summed or subtracted; fewer samples than completed executions leaves attribution unfinished"),
        ));
    }
    let objective = format!("direct-verify-c{OBJECTIVE_CLIENTS}");
    base.criteria = vec![
        Criterion::limit(
            "overhead-p99",
            "overhead_p99_ms",
            &[objective],
            Op::Lt,
            OVERHEAD_LIMIT_MS,
        )
        .percentile(99),
        Criterion::goal(
            "agent-overhead-p99",
            "agent_overhead_p99_ms",
            &steps,
            Op::Lt,
            OVERHEAD_LIMIT_MS,
        )
        .percentile(99),
        Criterion::every("no-errors", "errors", &answered, Op::Le, 0.0),
        Criterion::every("correct-verdicts", "wrong", &correct, Op::Le, 0.0),
        Criterion::every("no-lost-evidence", "lost_writes", &answered, Op::Le, 0.0),
        Criterion::every("reconciled", "unreconciled", &conversed, Op::Le, 0.0),
    ];
    if !queued.is_empty() {
        // Zero limits no latency: these only hold each window to the p99
        // sample floor.
        base.criteria.extend(
            [
                ("commit-samples", "commit_p99_ms"),
                ("queue-wait-samples", "queue_wait_p99_ms"),
            ]
            .map(|(id, metric)| Criterion::every(id, metric, &queued, Op::Ge, 0.0).percentile(99)),
        );
    }
    if !paced.is_empty() {
        base.criteria.extend(
            [
                ("invocation-p99", "client_ready_p99_ms", CLIENT_GOAL_MS),
                ("arrival-p99", "scheduled_ready_p99_ms", CLIENT_GOAL_MS),
                ("server-http-p99", "server_http_p99_ms", OVERHEAD_LIMIT_MS),
            ]
            .map(|(id, metric, limit)| {
                Criterion::goal(id, metric, &paced, Op::Lt, limit).percentile(99)
            }),
        );
    }
    if mixed {
        // The direct stream is the window's `arrivals`, which the runner
        // holds to the same two rules.
        let lateness_ms = base.validity.lateness_p99_us / 1e3;
        base.criteria.extend([
            Criterion::every("queued-sent", "queued_unsent", &mixes, Op::Le, 0.0),
            Criterion::every(
                "queued-lateness",
                "queued_lateness_p99_ms",
                &mixes,
                Op::Le,
                lateness_ms,
            )
            .percentile(99),
            Criterion::goal("job-backlog", "job_backlog_rising", &mixes, Op::Le, 0.0),
            Criterion::goal(
                "scribe-backlog",
                "scribe_backlog_rising",
                &mixes,
                Op::Le,
                0.0,
            ),
        ]);
    }
    base
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use wyrd_capacity::experiment::{
        Declaration, Engine, HostRecord, Invocation, Level, Mode, Rule, Source, Validity,
    };

    use super::{OVERHEAD_LIMIT_MS, declare};

    /// The default L1 populations: Rust, Python, and TypeScript at 1 and
    /// 64 clients.
    const STEPS: [&str; 9] = [
        "direct-verify-c1",
        "direct-verify-c64",
        "direct-verify-r3000",
        "direct-verify-python-c1",
        "direct-verify-python-c64",
        "direct-verify-python-r3000",
        "direct-verify-typescript-c1",
        "direct-verify-typescript-c64",
        "direct-verify-typescript-r3000",
    ];

    /// A clean base declaration with no release binary.
    pub(super) fn base() -> Declaration {
        Declaration {
            engine: Engine::Verification,
            experiment: String::new(),
            level: Level::One,
            question: String::new(),
            timing: Level::timing(),
            validity: Validity::default(),
            variables: BTreeMap::new(),
            controls: BTreeMap::new(),
            metrics: Vec::new(),
            criteria: Vec::new(),
            steps: Vec::new(),
            selection: None,
            source: Source::from_diff("0123456789abcdef".to_owned(), b"", false),
            build: serde_json::Value::Null,
            command: Invocation::new(&[], &[]),
            host: HostRecord {
                os: "linux".to_owned(),
                os_version: "test".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "test".to_owned(),
                logical_cpus: 8,
                memory_bytes: 1 << 34,
                storage: "file://".to_owned(),
                fingerprint: "test".to_owned(),
            },
            mode: Mode::Full,
        }
    }

    /// The command line `arguments` after the program name.
    fn line(arguments: &[&str]) -> Vec<String> {
        std::iter::once("capacity")
            .chain(arguments.iter().copied())
            .map(str::to_owned)
            .collect()
    }

    /// L1 declares the full direct sweep, judges the strict overhead only at
    /// 64 clients with enough p99 samples, keeps correctness in every
    /// repetition, and admits its workload.
    ///
    /// # Panics
    ///
    /// Panics when the declaration drifts from the approved L1 matrix.
    #[test]
    fn level_one_declares_direct_sweep_and_strict_objective() {
        let declaration = declare(&line(&[]), base()).expect("L1 declares without flags");
        let steps: Vec<&str> = declaration
            .steps
            .iter()
            .map(|step| step.id.as_str())
            .collect();
        assert_eq!(steps, STEPS);
        let expected = [
            ("rust", 1, None),
            ("rust", 64, None),
            ("rust", 64, Some(3_000)),
            ("python", 1, None),
            ("python", 64, None),
            ("python", 64, Some(3_000)),
            ("typescript", 1, None),
            ("typescript", 64, None),
            ("typescript", 64, Some(3_000)),
        ];
        for (step, (language, clients, rate)) in declaration.steps.iter().zip(expected) {
            assert_eq!(step.text("op"), Some("verify"), "{}", step.id);
            assert_eq!(step.text("check"), Some("canonical"), "{}", step.id);
            assert_eq!(step.text("language"), Some(language), "{}", step.id);
            assert_eq!(step.number("clients"), Some(clients), "{}", step.id);
            assert_eq!(step.number("rate"), rate, "{}", step.id);
        }
        let processes = declaration.controls["processes"]
            .as_str()
            .expect("the process model is recorded");
        for named in [
            "prestarted threads",
            "bounded Promise",
            "include the controller and provider",
        ] {
            assert!(processes.contains(named), "{named}: {processes}");
        }
        for id in ["client_cpu_seconds", "client_peak_memory_bytes"] {
            assert!(
                declaration.metrics.iter().any(|metric| metric.id == id),
                "{id} is declared"
            );
        }
        assert_eq!(
            declaration.controls["workload_version"],
            super::CANONICAL_VERSION
        );
        let fixture = declaration.controls["fixture"]
            .as_str()
            .expect("the fixture is recorded");
        for named in [
            super::workload::CANONICAL_VERIFIER,
            "one Assert and two Agent checks",
            "four governed provider exchanges and two `code.run` operations",
            "L2",
        ] {
            assert!(fixture.contains(named), "{named}: {fixture}");
        }
        let limits = declaration.controls["limits"]
            .as_str()
            .expect("the limits are recorded");
        for named in [
            "workspaces",
            "Python workers",
            "wait fairly per tenant for shared process memory",
            "never a pool resize",
        ] {
            assert!(limits.contains(named), "{named}: {limits}");
        }
        assert!(
            !limits.contains("waiters"),
            "no fixed waiter count: {limits}"
        );
        for id in [
            "client_p50_ms",
            "client_p95_ms",
            "client_p99_ms",
            "client_ready_p50_ms",
            "client_ready_p95_ms",
            "client_ready_p99_ms",
        ] {
            let metric = declaration
                .metric(id)
                .unwrap_or_else(|| panic!("total client field {id} is declared"));
            assert!(
                metric.boundary.starts_with("client: end-to-end"),
                "{id} is a total: {}",
                metric.boundary
            );
        }
        assert!(
            declaration
                .metrics
                .iter()
                .all(|metric| !metric.id.contains("adjusted")),
            "no client metric subtracts work"
        );
        assert!(
            declaration
                .criteria
                .iter()
                .all(|criterion| !criterion.metric.starts_with("client")),
            "no client target is judged"
        );
        for (observation, _, _) in super::run::ENVELOPES {
            assert!(
                declaration
                    .metrics
                    .iter()
                    .any(|metric| metric.id.contains(&format!("{observation}."))),
                "{observation} attributes engine time"
            );
        }
        let reconciled = declaration
            .criteria
            .iter()
            .find(|criterion| criterion.id == "reconciled")
            .expect("per-request reconciliation is judged");
        assert_eq!(reconciled.steps, steps);
        assert!(declaration.metric("unreconciled").is_some());
        for diagnostic in ["driver.fixture.upstream.", "gateway.phase.route."] {
            assert!(
                declaration
                    .metrics
                    .iter()
                    .any(|metric| metric.id.contains(diagnostic)),
                "{diagnostic} is declared: every canonical exchange is a governed model call"
            );
        }
        let overhead = declaration
            .criteria
            .iter()
            .find(|criterion| criterion.id == "overhead-p99")
            .expect("the overhead objective is declared");
        assert_eq!(overhead.steps, ["direct-verify-c64"]);
        assert_eq!(overhead.percentile, Some(99));
        assert!(matches!(
            overhead.rule,
            Rule { op: wyrd_capacity::experiment::Op::Lt, limit, .. } if (limit - OVERHEAD_LIMIT_MS).abs() < f64::EPSILON
        ));
        for id in ["no-errors", "correct-verdicts"] {
            let criterion = declaration
                .criteria
                .iter()
                .find(|c| c.id == id)
                .expect("declared");
            assert_eq!(criterion.steps, STEPS, "{id} covers every language");
            assert!(matches!(
                criterion.rule,
                Rule {
                    over: wyrd_capacity::experiment::Over::Every,
                    ..
                }
            ));
        }
        for id in [
            "rate",
            "p50_ms",
            "p95_ms",
            "p99_ms",
            "errors",
            "verifications_per_cpu_s",
            "cpu_us_per_verification",
        ] {
            assert!(declaration.metric(id).is_some(), "{id} is declared");
        }
        assert_eq!(declaration.refusals(), Vec::new());
    }

    /// A named sweep count adds one Rust closed-loop step in client order
    /// and leaves the default declaration and other languages unchanged.
    ///
    /// # Panics
    ///
    /// Panics when a sweep step is missing, misordered, or not a Rust
    /// closed-loop step.
    #[test]
    fn sweep_steps_are_rust_only_and_declared_when_named() {
        let selected = line(&["--steps", "direct-verify-c16,direct-verify-c4"]);
        let declaration = declare(&selected, base()).expect("L1 declares sweep steps");
        let ids: Vec<&str> = declaration
            .steps
            .iter()
            .map(|step| step.id.as_str())
            .collect();
        assert_eq!(
            &ids[..5],
            [
                "direct-verify-c1",
                "direct-verify-c4",
                "direct-verify-c16",
                "direct-verify-c64",
                "direct-verify-r3000"
            ]
        );
        assert_eq!(&ids[5..], &STEPS[3..]);
        let c16 = &declaration.steps[2];
        assert_eq!(c16.number("clients"), Some(16));
        assert_eq!(c16.text("language"), Some("rust"));
        assert_eq!(c16.number("rate"), None);
    }

    /// Every SDK can be offered single-Assert arrivals below, at, and above
    /// the target rate; each named step paces its window at the rate it
    /// names, its correctness is judged, and its record carries the Assert
    /// workload's version. None is declared by default.
    ///
    /// # Panics
    ///
    /// Panics when a rate leaks into the routine run, does not reach its
    /// step, or leaves the workload's identity unchanged.
    #[test]
    fn assert_rates_are_selectable_for_every_sdk() {
        let routine = declare(&line(&[]), base()).expect("L1 declares");
        assert_eq!(
            routine.controls["workload_version"],
            super::CANONICAL_VERSION
        );
        for (language, prefix) in [
            ("rust", "direct-verify-assert"),
            ("python", "direct-verify-assert-python"),
            ("typescript", "direct-verify-assert-typescript"),
        ] {
            for rate in [2_000, 3_000, 4_000] {
                let id = format!("{prefix}-r{rate}");
                assert!(routine.steps.iter().all(|step| step.id != id));
                let declaration =
                    declare(&line(&["--steps", &id]), base()).expect("a named rate is declared");
                let step = declaration.steps.last().expect("it is declared last");
                assert_eq!(step.id, id);
                assert_eq!(declaration.steps.len(), STEPS.len() + 1);
                assert_eq!(step.number("rate"), Some(rate));
                assert_eq!(step.number("clients"), Some(64));
                assert_eq!(step.text("language"), Some(language));
                assert_eq!(step.text("check"), Some("assert"));
                assert_eq!(
                    declaration.controls["workload_version"],
                    super::ASSERT_VERSION
                );
                for id in ["no-errors", "correct-verdicts", "no-lost-evidence"] {
                    let criterion = declaration
                        .criteria
                        .iter()
                        .find(|criterion| criterion.id == id)
                        .expect("correctness is declared");
                    assert!(criterion.steps.contains(&step.id), "{id}");
                }
                for (id, metric, limit) in [
                    ("invocation-p99", "client_ready_p99_ms", 2.0),
                    ("arrival-p99", "scheduled_ready_p99_ms", 2.0),
                    ("server-http-p99", "server_http_p99_ms", 0.5),
                ] {
                    let goal = declaration
                        .criteria
                        .iter()
                        .find(|criterion| criterion.id == id)
                        .expect("the goal is declared");
                    assert_eq!(goal.steps, [step.id.as_str()], "{id}");
                    assert_eq!(goal.metric, metric);
                    assert_eq!(goal.percentile, Some(99));
                    assert_eq!(
                        goal.rule,
                        Rule {
                            op: wyrd_capacity::experiment::Op::Lt,
                            limit,
                            over: wyrd_capacity::experiment::Over::Each,
                        }
                    );
                    assert!(declaration.metric(metric).is_some());
                    assert!(routine.criteria.iter().all(|criterion| criterion.id != id));
                }
                assert_eq!(declaration.refusals(), Vec::new());
            }
        }
    }

    /// Queued steps exist only when named: each submits its workload at the
    /// depth it names, is judged for correctness but by no direct latency
    /// goal, and only the canonical one reconciles a provider ledger.
    ///
    /// # Panics
    ///
    /// Panics when a queued step leaks into the routine run, loses its depth
    /// or workload, or escapes its ledger.
    #[test]
    fn queued_steps_are_selectable_and_reconcile_their_agents() {
        let routine = declare(&line(&[]), base()).expect("L1 declares");
        for (id, check, depth) in [
            ("queued-verify-assert-d32", "assert", 32),
            ("queued-verify-assert-d64", "assert", 64),
            ("queued-verify-assert-d128", "assert", 128),
            ("queued-verify-d64", "canonical", 64),
        ] {
            assert!(routine.steps.iter().all(|step| step.id != id));
            let declaration =
                declare(&line(&["--steps", id]), base()).expect("a named depth is declared");
            assert_eq!(declaration.steps.len(), STEPS.len() + 1);
            let step = declaration.steps.last().expect("it is declared last");
            assert_eq!(step.id, id);
            assert_eq!(step.text("op"), Some("submit"));
            assert_eq!(step.text("check"), Some(check));
            assert_eq!(step.number("depth"), Some(depth));
            let version = if check == "assert" {
                super::ASSERT_VERSION
            } else {
                super::CANONICAL_VERSION
            };
            assert_eq!(declaration.controls["workload_version"], version);
            let judged: Vec<&str> = declaration
                .criteria
                .iter()
                .filter(|criterion| criterion.steps.iter().any(|step| step == id))
                .map(|criterion| criterion.id.as_str())
                .collect();
            let mut expected = vec!["no-errors", "no-lost-evidence"];
            expected.extend((check == "canonical").then_some("reconciled"));
            expected.extend(["commit-samples", "queue-wait-samples"]);
            assert_eq!(judged, expected, "{id}");
            for metric in [
                "commit_p99_ms",
                "queue_wait_p99_ms",
                "outstanding_depth",
                "driver_headroom",
            ] {
                assert!(declaration.metric(metric).is_some(), "{metric}");
                assert!(routine.metric(metric).is_none(), "{metric}");
            }
            assert_eq!(declaration.refusals(), Vec::new());
        }
    }

    /// The mixed step carries the direct step's goals and the queued step's
    /// sample floors, holds the queued stream's sends and their lateness as
    /// strictly as the direct one's, judges each backlog as a goal, and takes
    /// its submission rate only from a queue reference.
    ///
    /// # Panics
    ///
    /// Panics when a stream goes unjudged, a rate is assumed, or the step
    /// leaks into the routine run.
    #[test]
    fn the_mixed_step_judges_both_streams() {
        let routine = declare(&line(&[]), base()).expect("L1 declares");
        assert!(routine.steps.iter().all(|step| step.id != super::MIXED));
        let arguments = line(&["--steps", super::MIXED]);
        let mut declaration = declare(&arguments, base()).expect("the mixed step is declared");
        assert_eq!(declaration.refusals(), Vec::new());
        let judged: Vec<(&str, bool)> = declaration
            .criteria
            .iter()
            .filter(|criterion| criterion.steps.iter().any(|step| step == super::MIXED))
            .map(|criterion| {
                (
                    criterion.id.as_str(),
                    criterion.rule.over == wyrd_capacity::experiment::Over::Each,
                )
            })
            .collect();
        assert_eq!(
            judged,
            [
                ("no-errors", false),
                ("correct-verdicts", false),
                ("no-lost-evidence", false),
                ("commit-samples", false),
                ("queue-wait-samples", false),
                ("invocation-p99", true),
                ("arrival-p99", true),
                ("server-http-p99", true),
                ("queued-sent", false),
                ("queued-lateness", false),
                ("job-backlog", true),
                ("scribe-backlog", true),
            ]
        );
        let step = declaration.steps.last().expect("it is declared last");
        assert_eq!(
            [
                step.number("rate"),
                step.number("clients"),
                step.number("depth")
            ],
            [Some(3_000), Some(64), Some(64)]
        );
        assert!(!step.params.contains_key("submit_rate"));
        let reference = super::reference::tests::reference(1_000.0);
        super::offer(&mut declaration, &reference);
        let step = declaration.steps.last().expect("it is declared last");
        assert_eq!(step.params["submit_rate"], 500.0);
        assert_eq!(
            declaration.controls["queue_reference"]["status"],
            "provisional"
        );
    }

    /// A run prepares only the client languages its named steps use.
    ///
    /// # Panics
    ///
    /// Panics when a Rust selection brings an SDK runtime, or one SDK's
    /// brings the other's.
    #[test]
    fn a_run_uses_only_its_steps_languages() {
        use super::Language::{Python, Rust, TypeScript};
        for (steps, expected) in [
            ("direct-verify-assert-r3000", &[Rust][..]),
            (super::MIXED, &[Rust]),
            ("queued-verify-assert-d64", &[Rust]),
            ("direct-verify-assert-python-r3000", &[Python]),
            ("direct-verify-typescript-r3000", &[TypeScript]),
            ("direct-verify-c1, direct-verify-python-c1", &[Rust, Python]),
        ] {
            let arguments = line(&["--steps", steps]);
            let declaration = declare(&arguments, base()).expect("the steps declare");
            let used = super::languages(&declaration, &arguments).expect("declared languages");
            assert_eq!(used.into_iter().collect::<Vec<_>>(), expected, "{steps}");
        }
    }

    /// The model steps exist only when `--steps` names one: the default L1
    /// declaration is unchanged, and a model run adds both counts with the
    /// `model` check over the same SDK `verify` flow, records the local
    /// fixture and what it leaves unexercised, owes the provider's answers
    /// as driver diagnostics, keeps the overhead objective on the assertion
    /// step alone, and refuses an undeclared model step.
    ///
    /// # Panics
    ///
    /// Panics when a model step leaks into the default run or is judged by
    /// the overhead objective.
    #[test]
    fn model_steps_declare_the_existing_sdk_flow_and_local_fixture() {
        let default = declare(&line(&[]), base()).expect("L1 declares by default");
        let selected = line(&["--steps", "direct-verify-c1,direct-verify-model-c64"]);
        let mut model = declare(&selected, base()).expect("L1 declares model steps");
        let ids = |declaration: &Declaration| -> Vec<String> {
            declaration
                .steps
                .iter()
                .map(|step| step.id.clone())
                .collect()
        };
        assert_eq!(ids(&default), STEPS);
        assert!(!default.controls.contains_key("model"));
        assert_eq!(
            ids(&model),
            [
                &STEPS[..],
                &["direct-verify-model-c1", "direct-verify-model-c64"]
            ]
            .concat()
        );
        for step in &model.steps[STEPS.len()..] {
            assert_eq!(step.text("check"), Some("model"));
            assert_eq!(step.text("op"), Some("verify"));
        }
        let fixture = model.controls["model"]
            .as_str()
            .expect("the fixture is recorded");
        for named in [
            super::workload::JUDGE_DEPLOYMENT,
            "loopback plaintext HTTP/1.1",
            "unexercised: TLS",
        ] {
            assert!(fixture.contains(named), "{named}: {fixture}");
        }
        assert!(
            model
                .metrics
                .iter()
                .any(|metric| metric.id.contains("driver.fixture.upstream")),
            "the provider's answers are driver diagnostics"
        );
        let criterion = |id: &str| {
            model
                .criteria
                .iter()
                .find(|criterion| criterion.id == id)
                .expect("declared")
                .steps
                .clone()
        };
        assert_eq!(criterion("overhead-p99"), ["direct-verify-c64"]);
        for id in ["no-errors", "correct-verdicts", "no-lost-evidence"] {
            assert_eq!(
                criterion(id).len(),
                STEPS.len() + 2,
                "{id} covers the model steps"
            );
        }
        assert_eq!(model.refusals(), Vec::new());
        crate::levels::select(&mut model, &selected).expect("declared steps select");
        assert_eq!(
            model.selection.as_deref(),
            Some(
                &[
                    "direct-verify-c1".to_owned(),
                    "direct-verify-model-c64".to_owned()
                ][..]
            )
        );
        let unknown = line(&["--steps", "direct-verify-model-c2"]);
        let mut refused = declare(&unknown, base()).expect("declares");
        assert!(crate::levels::select(&mut refused, &unknown).is_err());
    }
}
