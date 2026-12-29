//! The Python sandbox against real `wyrd-server subprocess` Monty workers.
//!
//! Cargo builds this package's `wyrd-server` binary, which serves as its own
//! worker, in the same profile before it runs these tests.

use std::num::NonZeroUsize;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use monty_pool::{MountSpec, MountSpecMode};
use serde_json::{Map, Value, json};
use tokio::time::Instant;
use vala_verify_eval::BlockError;
use wyrd_runtime::resources::{ByteLedger, PressureState, ProcessResources};
use wyrd_server_verification::hosted::HostedLimits;
use wyrd_server_verification::hosted::sandbox::{CodeRun, Sandbox};
use wyrd_server_verification::hosted::workspace::{ScratchRoot, Staged, Workspace, Workspaces};
use wyrd_server_verification::telemetry::Envelopes;
use wyrd_spec::DataTenantId;

use wyrd_testing::server_journeys::{process, roomy, worker};

/// A sandbox under `limits` with no prewarmed workers.
///
/// # Panics
/// Panics when the pool cannot start.
async fn start(limits: HostedLimits) -> Sandbox {
    Sandbox::start(
        worker(),
        HostedLimits {
            monty_min_workers: 0,
            ..limits
        },
        &roomy(),
    )
    .await
    .expect("pool starts")
}

/// Run `entrypoint` in `source` with `inputs` and no mounts.
///
/// # Errors
/// Returns the sandbox's [`BlockError`] for refused or failed code.
///
/// # Panics
/// Panics when `inputs` is not a JSON object.
async fn run(
    sandbox: &Sandbox,
    source: &str,
    entrypoint: &str,
    inputs: Value,
) -> Result<CodeRun, BlockError> {
    let Value::Object(inputs) = inputs else {
        panic!("inputs are an object")
    };
    sandbox
        .run(
            DataTenantId::new_v7(),
            source,
            entrypoint,
            &inputs,
            Vec::new(),
            far(),
        )
        .await
}

/// A deadline no test reaches.
fn far() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

/// The value of the rendered Prometheus `series` (name and labels exactly as
/// rendered), or zero when no sample was recorded. Every series read here
/// counts operations, workers, events, or bytes.
///
/// # Panics
/// Panics when the sample's value is not a whole number.
fn sample(rendered: &str, series: &str) -> u64 {
    rendered
        .lines()
        .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
        .map_or(0, |value| value.parse().expect("a whole-number sample"))
}

/// The hosted capacity gauges a settled sandbox leaves at zero: active
/// operations and bytes, and runnable and suspended workers.
const SETTLED: [&str; 4] = [
    "wyrd_verification_hosted_operations{state=\"active\"}",
    "wyrd_verification_hosted_bytes{state=\"active\"}",
    "wyrd_verification_python_workers{state=\"runnable\"}",
    "wyrd_verification_python_workers{state=\"suspended\"}",
];

/// The failure's reason when it is terminal.
///
/// # Panics
/// Panics on success or a retryable failure.
fn terminal(result: Result<CodeRun, BlockError>) -> String {
    match result {
        Err(BlockError::Terminal { reason }) => reason,
        other => panic!("expected a terminal failure, got {other:?}"),
    }
}

/// Entry points receive JSON inputs, return JSON, and keep bounded prints;
/// nothing defined by one operation is visible to the next.
///
/// # Panics
/// Panics when values, prints, or state cross wrongly.
#[tokio::test]
async fn sandbox_runs_entrypoints_without_shared_state() {
    let limits = HostedLimits {
        tool_result_max_bytes: 64,
        ..HostedLimits::default()
    };
    let sandbox = start(limits).await;
    let ran = run(
        &sandbox,
        "seen = 1\ndef f(a):\n    for _ in range(100):\n        print('x' * 10)\n    return {'sum': a + 1}",
        "f",
        json!({"a": 1}),
    )
    .await
    .expect("runs");
    assert_eq!(ran.value, json!({"sum": 2}));
    assert_eq!(ran.output.len(), 64);

    let (value, output) = sandbox
        .exec(
            DataTenantId::new_v7(),
            "print('hi')\nx = 2\nx * 21".to_owned(),
            Vec::new(),
            Vec::new(),
            far(),
            None,
            None,
            &Envelopes::default(),
        )
        .await
        .expect("exec");
    assert_eq!((value.py_repr().as_str(), output.as_str()), ("42", "hi\n"));

    let reason = terminal(run(&sandbox, "def g():\n    return seen", "g", json!({})).await);
    assert!(reason.contains("NameError"), "{reason}");
    assert!(
        terminal(run(&sandbox, "", "f; import os", json!({})).await)
            .contains("not a Python function")
    );
}

/// Printed output is cut on a character boundary: a multibyte character
/// that would cross the cap is dropped whole, one that exactly fills it is
/// kept, and the sandbox keeps serving.
///
/// # Panics
/// Panics when output splits a character or the sandbox stops serving.
#[tokio::test]
async fn sandbox_cuts_output_on_character_boundaries() {
    let sandbox = start(HostedLimits {
        tool_result_max_bytes: 4,
        ..HostedLimits::default()
    })
    .await;
    for (text, kept) in [("abcé", "abc"), ("abé", "abé")] {
        let ran = run(
            &sandbox,
            &format!("def f():\n    print('{text}', end='')"),
            "f",
            json!({}),
        )
        .await
        .expect("runs");
        assert_eq!(ran.output, kept);
    }
}

/// Host files and functions are unreachable; mounts are the only paths, and
/// `/inputs` is read-only.
///
/// # Panics
/// Panics when host state is reachable or a mount mode is ignored.
#[tokio::test]
async fn sandbox_reaches_only_its_mounts() {
    let sandbox = start(HostedLimits::default()).await;
    for source in [
        "from pathlib import Path\ndef f():\n    return Path('/etc/hostname').read_text()",
        "def f():\n    return open('/etc/hostname').read()",
    ] {
        let reason = terminal(run(&sandbox, source, "f", json!({})).await);
        assert!(reason.contains("PermissionError"), "{reason}");
    }
    let reason = terminal(
        run(
            &sandbox,
            "import os\ndef f():\n    return os.getenv('HOME')",
            "f",
            json!({}),
        )
        .await,
    );
    assert!(reason.contains("not supported"), "{reason}");

    let inputs = tempfile::tempdir().expect("inputs");
    let work = tempfile::tempdir().expect("work");
    std::fs::write(inputs.path().join("a.txt"), "hello").expect("input written");
    let mounts = || {
        let mut writable =
            MountSpec::new("/work", work.path(), MountSpecMode::ReadWrite).expect("work");
        writable.write_bytes_limit = Some(16);
        vec![
            MountSpec::new("/inputs", inputs.path(), MountSpecMode::ReadOnly).expect("inputs"),
            writable,
        ]
    };
    let copy = "from pathlib import Path\ndef f():\n    text = Path('/inputs/a.txt').read_text()\n    Path('/work/b.txt').write_text(text)\n    return text";
    let ran = sandbox
        .run(
            DataTenantId::new_v7(),
            copy,
            "f",
            &Map::new(),
            mounts(),
            far(),
        )
        .await
        .expect("mounted run");
    assert_eq!(ran.value, json!("hello"));
    assert_eq!(
        std::fs::read_to_string(work.path().join("b.txt")).expect("work file"),
        "hello"
    );

    for source in [
        "from pathlib import Path\ndef f():\n    Path('/inputs/a.txt').write_text('x')",
        "from pathlib import Path\ndef f():\n    Path('/work/c.txt').write_text('x' * 64)",
    ] {
        terminal(
            sandbox
                .run(
                    DataTenantId::new_v7(),
                    source,
                    "f",
                    &Map::new(),
                    mounts(),
                    far(),
                )
                .await,
        );
    }
    assert_eq!(
        std::fs::read_to_string(inputs.path().join("a.txt")).expect("input"),
        "hello"
    );
}

/// Run `source` in `workspace` the way `code.run` does: as the only `/work`
/// writer, with the mounts measured when its turn comes.
///
/// # Errors
/// Returns the mount or sandbox [`BlockError`]; files written before a
/// failure stay and keep counting.
async fn write(
    sandbox: &Sandbox,
    workspace: &Arc<Workspace>,
    source: &str,
) -> Result<(), BlockError> {
    let writer = workspace.writer().await;
    let mounts = writer.mounts()?;
    sandbox
        .exec(
            DataTenantId::new_v7(),
            source.to_owned(),
            Vec::new(),
            mounts,
            far(),
            None,
            None,
            &Envelopes::default(),
        )
        .await
        .map(drop)
}

/// `/work` writes are limited across calls, not per call: each call gets
/// only the space earlier calls left, counting files a failed call wrote,
/// overwrites, concurrent writers, a cancelled writer, and the scratch
/// inputs already use.
///
/// # Panics
/// Panics when writes together exceed the limit, earlier files are lost, or
/// a cancelled writer keeps the lock.
#[tokio::test]
async fn workspace_writes_share_one_budget() {
    let limits = HostedLimits {
        work_write_max_bytes: 16,
        scratch_max_bytes: 24,
        ..HostedLimits::default()
    };
    let sandbox = start(limits).await;
    let workspace = Arc::new(
        Workspace::materialize(
            vec![Staged {
                path: "/inputs/a.bin".to_owned(),
                bytes: vec![0; 4],
                format: None,
                sources: std::collections::BTreeSet::new(),
            }],
            limits,
            None,
        )
        .expect("workspace"),
    );
    let put = |name: &str, size: usize, then: &str| {
        format!("from pathlib import Path\nPath('/work/{name}').write_text('x' * {size})\n{then}")
    };
    // Written, then the call fails: the bytes still count.
    assert!(
        write(&sandbox, &workspace, &put("a", 8, "1 / 0"))
            .await
            .is_err()
    );
    // 16 allowed, 8 held: overwriting `a` with 8 more does not fit.
    assert!(write(&sandbox, &workspace, &put("a", 9, "")).await.is_err());
    write(&sandbox, &workspace, &put("b", 4, ""))
        .await
        .expect("fits");
    let (c, d) = (put("c", 4, ""), put("d", 4, ""));
    let (left, right) = tokio::join!(
        write(&sandbox, &workspace, &c),
        write(&sandbox, &workspace, &d),
    );
    assert_eq!(usize::from(left.is_ok()) + usize::from(right.is_ok()), 1);
    let work = workspace.work_dir();
    let held: u64 = std::fs::read_dir(&work)
        .expect("work")
        .map(|entry| entry.expect("entry").metadata().expect("meta").len())
        .sum();
    assert_eq!(held, 16);
    assert_eq!(
        std::fs::read_to_string(work.join("a")).expect("a"),
        "x".repeat(8)
    );

    // Inputs leave 20 bytes of scratch, so /work gets 12 of its 16.
    let tight = Arc::new(
        Workspace::materialize(
            vec![Staged {
                path: "/inputs/a.bin".to_owned(),
                bytes: vec![0; 12],
                format: None,
                sources: std::collections::BTreeSet::new(),
            }],
            HostedLimits {
                scratch_max_bytes: 24,
                ..limits
            },
            None,
        )
        .expect("workspace"),
    );
    assert!(write(&sandbox, &tight, &put("a", 13, "")).await.is_err());
    write(&sandbox, &tight, &put("a", 12, ""))
        .await
        .expect("fits");

    // A writer cancelled mid-call frees the writer lock; whatever it wrote
    // still counts, and the next writer gets only what is left.
    let fresh = Arc::new(Workspace::materialize(Vec::new(), limits, None).expect("workspace"));
    let cancelled = tokio::time::timeout(
        Duration::from_secs(3),
        Box::pin(write(
            &sandbox,
            &fresh,
            &put("a", 8, "while True:\n    pass"),
        )),
    )
    .await;
    assert!(cancelled.is_err(), "the endless writer was cancelled");
    assert!(write(&sandbox, &fresh, &put("b", 9, "")).await.is_err());
    write(&sandbox, &fresh, &put("b", 8, ""))
        .await
        .expect("the lock is free and the rest fits");
}

/// A Python `/work` write that process scratch cannot hold stops the
/// operation busy before it runs, even when the program catches `OSError`,
/// so process load never reaches the program or its result; a write that
/// fits is charged exactly its bytes.
///
/// # Panics
/// Panics when the refused write reaches Python, lands, or leaves a charge,
/// or a write that fits is refused or charged wrongly.
#[tokio::test]
async fn python_writes_beyond_process_scratch_stop_busy() {
    let limits = HostedLimits {
        monty_min_workers: 0,
        ..HostedLimits::default()
    };
    let sandbox = start(limits).await;
    let scratch = ByteLedger::new(8);
    let workspace = Arc::new(
        Workspace::materialize(
            Vec::new(),
            limits,
            ScratchRoot {
                dir: std::env::temp_dir(),
                ledger: scratch.clone(),
            },
        )
        .expect("workspace"),
    );
    let envelopes = Envelopes::default();
    let exec = |size: usize| {
        let source = format!(
            "from pathlib import Path\ntry:\n    Path('/work/a').write_text('x' * {size})\n    result = 'written'\nexcept OSError:\n    result = 'caught'\nresult"
        );
        let mounts = workspace.mounts().expect("mounts");
        sandbox.exec(
            DataTenantId::new_v7(),
            source,
            Vec::new(),
            mounts,
            far(),
            Some(&workspace),
            None,
            &envelopes,
        )
    };

    let refused = exec(16).await.expect_err("process scratch is full");
    assert!(
        matches!(&refused, BlockError::Busy { reason } if reason.contains("scratch")),
        "{refused}"
    );
    assert_eq!(scratch.used(), 0, "the refused write leaves no charge");
    assert!(
        !workspace.mounts().expect("mounts")[1]
            .host_path()
            .join("a")
            .exists()
    );

    let (value, _) = exec(4).await.expect("the write fits");
    assert_eq!(value.py_repr(), "'written'");
    assert_eq!(scratch.used(), 4);
}

/// Memory and time breaches end only the offending operation, and the
/// sandbox keeps serving.
///
/// The two ceilings are independent and neither takes precedence, so each
/// breach runs where only its own ceiling can be reached first: memory under
/// a small allocation budget and the default deadline, time under a short
/// deadline with code that allocates nothing.
///
/// # Panics
/// Panics when a breach succeeds or poisons the pool.
#[tokio::test]
async fn sandbox_contains_runaway_code() {
    let sandbox = start(HostedLimits {
        monty_memory_bytes: 16 * 1024 * 1024,
        ..HostedLimits::default()
    })
    .await;
    let reason = terminal(
        run(
            &sandbox,
            "def f():\n    return len('x' * (512 * 1024 * 1024))",
            "f",
            json!({}),
        )
        .await,
    );
    assert!(reason.contains("MemoryError"), "{reason}");
    // Small allocations pass every size precheck, so only the worker
    // allocator's live-byte count can stop this growth.
    let reason = terminal(
        run(
            &sandbox,
            "def f():\n    xs = []\n    while True:\n        xs.append('x' * 4096)",
            "f",
            json!({}),
        )
        .await,
    );
    assert!(reason.contains("MemoryError"), "{reason}");
    assert_eq!(
        run(&sandbox, "def f():\n    return 1", "f", json!({}))
            .await
            .expect("still serves after memory breaches")
            .value,
        json!(1)
    );
    let sandbox = start(HostedLimits {
        code_timeout: Duration::from_secs(1),
        ..HostedLimits::default()
    })
    .await;
    let reason = terminal(
        run(
            &sandbox,
            "def f():\n    while True:\n        pass",
            "f",
            json!({}),
        )
        .await,
    );
    assert!(reason.contains("time limit"), "{reason}");
    assert_eq!(
        run(&sandbox, "def f():\n    return 1", "f", json!({}))
            .await
            .expect("still serves after a time breach")
            .value,
        json!(1)
    );
}

/// An overcommitted worker makes process pressure critical before the call
/// returns, so work submitted right after it is already refused admission;
/// dropping the observation lets pressure recover.
///
/// # Panics
/// Panics when pressure is not critical as the call returns, or never
/// recovers once the observation drops.
#[tokio::test]
async fn overcommitted_worker_is_critical_at_once() {
    let process = process(256 << 20);
    let workloads = process.workloads().clone();
    let sandbox = Sandbox::start(worker(), HostedLimits::default(), &process)
        .await
        .expect("pool starts");
    let held = sandbox.overcommit_for_test();
    assert_eq!(
        workloads.pressure().state,
        PressureState::Critical,
        "overcommitment is observed before the call returns"
    );
    drop(held);
    until("pressure recovers", || {
        (workloads.pressure().state == PressureState::Normal).then_some(())
    })
    .await;
}

/// Process pressure pauses new operations whose inputs fit: with memory
/// held as verification work, one whose deadline passes is busy, the process-capacity refusal the engine defers rather
/// than retries or judges, and once pressure recovers the next one runs.
///
/// # Panics
/// Panics when an operation starts under that pressure, its refusal is
/// not busy, or work does not resume after recovery.
#[tokio::test]
async fn sandbox_pauses_under_process_pressure() {
    let limits = HostedLimits {
        monty_min_workers: 0,
        code_timeout: Duration::from_secs(5),
        ..HostedLimits::default()
    };
    let process = process(256 << 20);
    let workloads = process.workloads().clone();
    let sandbox = Sandbox::start(worker(), limits, &process)
        .await
        .expect("pool starts");
    // Room for the operation's inputs, so it waits on pressure instead of
    // being refused memory at once.
    let occupied = sandbox.occupy_for_test(1 << 20);
    until("the held ledger contends", || {
        (workloads.pressure().state != PressureState::Normal).then_some(())
    })
    .await;
    let soon = Instant::now() + Duration::from_millis(300);
    match sandbox
        .run(
            DataTenantId::new_v7(),
            "def f():\n    return 1",
            "f",
            &Map::new(),
            Vec::new(),
            soon,
        )
        .await
    {
        Err(BlockError::Busy { reason }) => assert!(reason.contains("pressure"), "{reason}"),
        other => panic!("expected a busy pressure refusal, got {other:?}"),
    }
    assert_eq!(
        sandbox.waiting(),
        0,
        "the refused operation stopped waiting"
    );
    drop(occupied);
    let ran = run(&sandbox, "def f():\n    return 1", "f", json!({}))
        .await
        .expect("the operation runs once pressure recovers");
    assert_eq!(ran.value, json!(1));
}

/// Shutdown reaps every worker by its deadline and closes admission, and
/// never reports a checkout still running as settled.
///
/// A spinning operation holds the only worker when the first shutdown's
/// short deadline passes, so that shutdown reports `false`; the spin still
/// ends as a terminal failure rather than hanging. Repeating shutdown is safe
/// and settles. A sandbox whose operations all finished settles at once, and
/// either sandbox then refuses new work as busy.
///
/// # Panics
/// Panics when a busy checkout is reported settled, shutdown does not
/// settle once idle, or a closed sandbox admits work.
#[tokio::test]
async fn sandbox_shutdown_settles_checkouts_and_reaps_workers() {
    let busy = start(HostedLimits {
        code_timeout: Duration::from_secs(2),
        ..HostedLimits::default()
    })
    .await;
    let spin = "def f():\n    while True:\n        pass";
    // `join!` polls the spin first, and its admission is taken before its
    // first await, so shutdown always finds the checkout live.
    let (spun, settled) = tokio::join!(
        run(&busy, spin, "f", json!({})),
        busy.shutdown(Instant::now() + Duration::from_millis(200)),
    );
    assert!(!settled, "a live checkout is never reported settled");
    terminal(spun);
    assert!(busy.shutdown(far()).await, "a repeated shutdown settles");

    let idle = start(HostedLimits::default()).await;
    let answered = run(&idle, "def f():\n    return 1", "f", json!({}))
        .await
        .expect("the operation answers");
    assert_eq!(answered.value, json!(1));
    assert!(idle.shutdown(far()).await, "an idle sandbox settles");
    for closed in [&busy, &idle] {
        match run(closed, "def f():\n    return 1", "f", json!({})).await {
            Err(BlockError::Busy { .. }) => {}
            other => panic!("a closed sandbox refuses work as busy, got {other:?}"),
        }
    }
}

/// Whether process `pid` still exists, zombie or not, by asking `ps`, which
/// both supported platforms ship.
///
/// # Panics
/// Panics when `ps` cannot run.
fn exists(pid: u32) -> bool {
    Command::new("ps")
        .args(["-p", &pid.to_string()])
        .stdout(Stdio::null())
        .status()
        .expect("ps runs")
        .success()
}

/// The most an idle worker reports after a reset: a small fraction of the
/// default 256 MiB session budget.
const IDLE_WORKER_BYTES: u64 = 64 << 20;

/// Poll `ready` until it yields, failing with `what` after ten seconds.
///
/// # Panics
/// Panics when `ready` never yields.
async fn until<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Send `signal` (such as `-STOP`) to process `pid` with `kill`.
///
/// # Panics
/// Panics when `kill` cannot run or fails.
fn signal(pid: u32, signal: &str) {
    assert!(
        Command::new("kill")
            .args([signal, &pid.to_string()])
            .status()
            .expect("kill runs")
            .success(),
        "kill {signal} {pid}"
    );
}

/// A worker that stops reporting keeps its last observed bytes and stops new
/// work once its sample is older than 500 ms; when it reports again the same
/// worker serves, and once it is killed its charge returns only after the
/// process is gone.
///
/// # Panics
/// Panics when a stale worker's charge drops, new work runs while it is
/// stale, recovery does not reuse it, or its charge returns early or never.
#[tokio::test]
async fn stale_worker_telemetry_stops_new_work_without_freeing_usage() {
    let process = roomy();
    let memory = process.memory().clone();
    let sandbox = Sandbox::start(
        worker(),
        HostedLimits {
            monty_min_workers: 0,
            ..HostedLimits::default()
        },
        &process,
    )
    .await
    .expect("pool starts");
    let one = "def f():\n    return 1";
    run(&sandbox, one, "f", json!({}))
        .await
        .expect("the first operation runs");
    let pid = sandbox.idle_worker_pids()[0];
    let observed = until("the idle worker reports", || {
        let bytes = sandbox.worker_bytes();
        (bytes > 0).then_some(bytes)
    })
    .await;

    signal(pid, "-STOP");
    until("the stopped worker turns stale", || {
        (sandbox.stale_workers() == 1).then_some(())
    })
    .await;
    assert_eq!(
        sandbox.worker_bytes(),
        observed,
        "a stale worker keeps its last usage"
    );
    assert_eq!(memory.used(), observed);
    let soon = Instant::now() + Duration::from_millis(300);
    let waited = sandbox
        .run(
            DataTenantId::new_v7(),
            one,
            "f",
            &Map::new(),
            Vec::new(),
            soon,
        )
        .await;
    match waited {
        Err(BlockError::Busy { reason }) => assert!(reason.contains("telemetry"), "{reason}"),
        other => panic!("new work waits for stale telemetry, got {other:?}"),
    }
    assert_eq!(
        sandbox.idle_worker_pids(),
        [pid],
        "no worker started meanwhile"
    );

    signal(pid, "-CONT");
    run(&sandbox, one, "f", json!({}))
        .await
        .expect("work resumes once it reports");
    assert_eq!(
        sandbox.idle_worker_pids(),
        [pid],
        "the recovered worker served"
    );

    signal(pid, "-KILL");
    settle(&sandbox, 0).await;
    assert_eq!(
        memory.used(),
        0,
        "the charge returned once the process was gone"
    );
}

/// Wait until every charged worker that is gone has had its charge returned
/// and `charged` workers remain, checking on every poll that no worker's
/// charge returned while its process still existed.
///
/// # Panics
/// Panics when a live worker lost its charge, or the charges do not settle
/// within ten seconds.
async fn settle(sandbox: &Sandbox, charged: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = sandbox.charged_worker_pids();
    loop {
        let now = sandbox.charged_worker_pids();
        for pid in seen.iter().filter(|pid| !now.contains(pid)) {
            assert!(
                !exists(*pid),
                "worker {pid} lost its charge while it still exists"
            );
        }
        if now.len() == charged {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "worker charges never settled: {now:?}"
        );
        seen = now;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// One healthy worker serves tenant A, then tenant B, then A again. Each
/// session starts fresh: B sees none of A's globals, mounts, or output, and
/// a Python error in B still resets the worker for reuse. Between sessions
/// the idle worker charges the bytes it reports: after a session that
/// allocated most of its budget and reset, that is a small fraction of the
/// budget.
///
/// # Panics
/// Panics when the process is not reused, a session sees another's state,
/// the idle worker's charge is not its observed bytes, or the worker metrics
/// do not count one spawn and a reset per session.
#[tokio::test]
async fn sandbox_reuses_processes_with_fresh_tenant_sessions() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let metrics = recorder.handle();
    let _recording = metrics::set_default_local_recorder(&recorder);
    let limits = HostedLimits {
        monty_min_workers: 0,
        ..HostedLimits::default()
    };
    let process = roomy();
    let memory = process.memory().clone();
    let sandbox = Sandbox::start(worker(), limits, &process)
        .await
        .expect("pool starts");
    let (a, b) = (DataTenantId::new_v7(), DataTenantId::new_v7());
    let inputs = tempfile::tempdir().expect("inputs");
    std::fs::write(inputs.path().join("secret.txt"), "for A").expect("input written");
    let mounts =
        || vec![MountSpec::new("/inputs", inputs.path(), MountSpecMode::ReadOnly).expect("inputs")];
    let envelopes = Envelopes::default();
    let exec = |tenant, code: &str, mounts| {
        sandbox.exec(
            tenant,
            code.to_owned(),
            Vec::new(),
            mounts,
            far(),
            None,
            None,
            &envelopes,
        )
    };

    let (value, output) = exec(
        a,
        "from pathlib import Path\nsecret = Path('/inputs/secret.txt').read_text()\nprint(secret)\nblob = 'x' * (200 * 1024 * 1024)\nlen(blob)",
        mounts(),
    )
    .await
    .expect("A runs");
    assert_eq!(
        (value.py_repr().as_str(), output.as_str()),
        ("209715200", "for A\n")
    );
    let pids = sandbox.idle_worker_pids();
    assert_eq!(pids.len(), 1, "A's worker returns to the pool");
    until("the reset worker charges only its observed bytes", || {
        let idle = sandbox.worker_bytes();
        (idle > 0 && idle < IDLE_WORKER_BYTES && memory.used() == idle).then_some(())
    })
    .await;

    for probe in ["secret", "blob", "open('/inputs/secret.txt').read()"] {
        let failed = exec(b, probe, Vec::new()).await;
        assert!(
            matches!(&failed, Err(BlockError::Terminal { reason }) if !reason.contains("for A")),
            "B must not see A's {probe}: {failed:?}"
        );
        assert_eq!(
            sandbox.idle_worker_pids(),
            pids,
            "a Python error still reuses the worker"
        );
    }
    let (value, output) = exec(b, "1 + 1", Vec::new()).await.expect("B runs");
    assert_eq!((value.py_repr().as_str(), output.as_str()), ("2", ""));
    let (value, _) = exec(
        a,
        "try:\n    secret\n    seen = True\nexcept NameError:\n    seen = False\nseen",
        Vec::new(),
    )
    .await
    .expect("A runs again");
    assert_eq!(value.py_repr(), "False");
    assert_eq!(
        sandbox.idle_worker_pids(),
        pids,
        "one process served every session"
    );
    assert_eq!(
        memory.used(),
        sandbox.worker_bytes(),
        "later sessions leave only the worker's observed bytes"
    );
    let rendered = metrics.render();
    let event = |event: &str| {
        sample(
            &rendered,
            &format!("wyrd_verification_python_worker_events_total{{event=\"{event}\"}}"),
        )
    };
    assert_eq!(
        (event("spawn"), event("reset"), event("reap")),
        (1, 6, 0),
        "one worker spawned and reset after each of six sessions: {rendered}"
    );
    for series in SETTLED {
        assert_eq!(sample(&rendered, series), 0, "{series}: {rendered}");
    }
}

/// A program suspended on the `/work` writer gives up its CPU lane while its
/// worker keeps reporting: with one effective CPU, another operation runs to
/// completion meanwhile, the suspended worker's samples show the blob it holds
/// although its turn never ended, and it finishes once the writer frees.
///
/// # Panics
/// Panics when the suspended program blocks the other operation, its worker's
/// held bytes never appear while suspended, or it does not finish, or the
/// metrics do not show one active, suspended operation.
#[tokio::test]
async fn suspended_sessions_release_runnable_capacity() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let metrics = recorder.handle();
    let _recording = metrics::set_default_local_recorder(&recorder);
    let limits = HostedLimits {
        monty_min_workers: 0,
        ..HostedLimits::default()
    };
    let process = ProcessResources::new(NonZeroUsize::MIN, 16 << 30, 16 << 30);
    let memory = process.memory().clone();
    let sandbox = Sandbox::start(worker(), limits, &process)
        .await
        .expect("pool starts");
    assert_eq!(sandbox.runnable_turns(), 1);
    let workspace = Arc::new(Workspace::materialize(Vec::new(), limits, None).expect("workspace"));
    let mounts = workspace.mounts().expect("mounts");
    let writer = workspace.writer().await;
    let envelopes = Envelopes::default();
    let code = "from pathlib import Path\nblob = 'x' * (100 * 1024 * 1024)\nPath('/work/a.txt').write_text('done')\nlen(blob)";
    let retained = code.len() as u64;
    let suspended = sandbox.exec(
        DataTenantId::new_v7(),
        code.to_owned(),
        Vec::new(),
        mounts,
        far(),
        Some(&workspace),
        None,
        &envelopes,
    );
    tokio::pin!(suspended);
    // Active, suspended, and holding no turn: with nothing else running, only
    // a program parked on the held writer shows this.
    let settled = || {
        let rendered = metrics.render();
        let [active, _, runnable, suspended] = SETTLED.map(|series| sample(&rendered, series));
        (active, runnable, suspended) == (1, 0, 1)
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !settled() {
        assert!(
            Instant::now() < deadline,
            "the program never parked on the writer"
        );
        tokio::select! {
            biased;
            ended = &mut suspended => panic!("the program ended while its writer was held: {ended:?}"),
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
    until(
        "the suspended worker reports its blob while its turn is held",
        || {
            (sandbox.worker_bytes() >= 100 << 20
                && memory.used() == sandbox.worker_bytes() + retained)
                .then_some(())
        },
    )
    .await;
    let other = run(&sandbox, "def f():\n    return 7", "f", json!({})).await;
    assert_eq!(other.expect("the other operation runs").value, json!(7));
    assert!(settled(), "{}", metrics.render());
    drop(writer);
    let (value, _) = suspended.await.expect("the program finishes");
    assert_eq!(value.py_repr(), "104857600");
    until("only the worker's own report stays charged", || {
        (memory.used() == sandbox.worker_bytes()).then_some(())
    })
    .await;
    assert_eq!(sandbox.runnable_turns(), 1);
    let rendered = metrics.render();
    for series in SETTLED {
        assert_eq!(sample(&rendered, series), 0, "{series}: {rendered}");
    }
}

/// A running Python turn holds one CPU lane for its whole duration: with one
/// effective CPU, no lane is free while a busy turn runs, and the lane
/// returns once its deadline ends the turn.
///
/// # Panics
/// Panics when the busy turn never runs, runs without its lane, finishes
/// before its deadline, or keeps the lane after it ends.
#[tokio::test]
async fn a_running_turn_holds_its_cpu_lane() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let metrics = recorder.handle();
    let _recording = metrics::set_default_local_recorder(&recorder);
    let limits = HostedLimits {
        monty_min_workers: 0,
        ..HostedLimits::default()
    };
    let process = ProcessResources::new(NonZeroUsize::MIN, 16 << 30, 16 << 30);
    let sandbox = Sandbox::start(worker(), limits, &process)
        .await
        .expect("pool starts");
    assert_eq!(sandbox.runnable_turns(), 1);
    let workspace = Arc::new(Workspace::materialize(Vec::new(), limits, None).expect("workspace"));
    let mounts = workspace.mounts().expect("mounts");
    let envelopes = Envelopes::default();
    let busy = sandbox.exec(
        DataTenantId::new_v7(),
        "while True:\n    pass".to_owned(),
        Vec::new(),
        mounts,
        Instant::now() + Duration::from_secs(3),
        Some(&workspace),
        None,
        &envelopes,
    );
    tokio::pin!(busy);
    let running = || {
        sample(
            &metrics.render(),
            "wyrd_verification_python_workers{state=\"runnable\"}",
        ) == 1
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !running() {
        assert!(Instant::now() < deadline, "the busy turn never ran");
        tokio::select! {
            biased;
            ended = &mut busy => panic!("the busy turn ended early: {ended:?}"),
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
    assert_eq!(
        sandbox.runnable_turns(),
        0,
        "the running turn holds the lane"
    );
    busy.await.expect_err("the deadline ends the busy turn");
    assert_eq!(
        sandbox.runnable_turns(),
        1,
        "the ended turn returns the lane"
    );
}

/// A worker killed by its time limit or by a cancelled operation keeps its whole charge until its process is gone,
/// and later operations still run.
///
/// # Panics
/// Panics when a charge returns while its process exists, it never
/// returns, or later work fails, or the worker telemetry does not count each
/// spawn, the one reset, and both reaps.
#[tokio::test]
async fn failed_workers_settle_before_capacity_returns() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let metrics = recorder.handle();
    let _recording = metrics::set_default_local_recorder(&recorder);
    let limits = HostedLimits {
        monty_min_workers: 0,
        code_timeout: Duration::from_secs(1),
        ..HostedLimits::default()
    };
    let process = roomy();
    let memory = process.memory().clone();
    let sandbox = Sandbox::start(worker(), limits, &process)
        .await
        .expect("pool starts");
    let spin = "def f():\n    while True:\n        pass";

    let reason = terminal(run(&sandbox, spin, "f", json!({})).await);
    assert!(reason.contains("time limit"), "{reason}");
    settle(&sandbox, 0).await;

    let cancelled = tokio::time::timeout(
        Duration::from_millis(300),
        Box::pin(run(&sandbox, spin, "f", json!({}))),
    )
    .await;
    assert!(cancelled.is_err(), "the spin is cancelled mid-run");
    settle(&sandbox, 0).await;
    assert_eq!(
        memory.used(),
        0,
        "every failed worker's charge returned once it was gone"
    );

    let ran = run(&sandbox, "def f():\n    return 1", "f", json!({}))
        .await
        .expect("later work runs");
    assert_eq!(ran.value, json!(1));
    assert_eq!(sandbox.charged_worker_pids().len(), 1);
    let rendered = metrics.render();
    let event = |event: &str| {
        sample(
            &rendered,
            &format!("wyrd_verification_python_worker_events_total{{event=\"{event}\"}}"),
        )
    };
    assert_eq!(
        (event("spawn"), event("reset"), event("reap")),
        (3, 1, 2),
        "two discarded workers reaped and a third reset: {rendered}"
    );
    for series in SETTLED {
        assert_eq!(sample(&rendered, series), 0, "{series}: {rendered}");
    }
}

/// Prewarmed workers are charged what they report, like any worker, and
/// critical pressure reclaims them before any operation is cancelled; the
/// pool then prewarms fresh workers back to `monty_min_workers`, and work
/// still runs.
///
/// # Panics
/// Panics when prewarmed workers are uncharged, survive the pressure, are
/// never replaced, or block later work.
#[tokio::test]
async fn prewarmed_workers_are_charged_and_reaped_under_pressure() {
    let limits = HostedLimits {
        monty_min_workers: 2,
        ..HostedLimits::default()
    };
    let process = process(1 << 30);
    let memory = process.memory().clone();
    let sandbox = Sandbox::start(worker(), limits, &process)
        .await
        .expect("pool starts");
    let warm = sandbox.idle_worker_pids();
    assert_eq!(warm.len(), 2, "both prewarmed workers start");
    until("prewarmed workers are charged what they report", || {
        let bytes = sandbox.worker_bytes();
        (bytes > 0 && memory.used() == bytes).then_some(())
    })
    .await;

    let occupied = sandbox.occupy_for_test(0);
    until("the prewarmed workers are reaped and uncharged", || {
        let charged = sandbox.charged_worker_pids();
        warm.iter()
            .all(|pid| !exists(*pid) && !charged.contains(pid))
            .then_some(())
    })
    .await;
    drop(occupied);
    let ran = run(&sandbox, "def f():\n    return 1", "f", json!({}))
        .await
        .expect("work runs after the reclaim");
    assert_eq!(ran.value, json!(1));
    until("the pool prewarms fresh workers again", || {
        let idle = sandbox.idle_worker_pids();
        (idle.len() == 2 && idle.iter().all(|pid| !warm.contains(pid))).then_some(())
    })
    .await;
}

/// Dropping a sandbox operation while Monty's real blocking mount worker is
/// paused inside host I/O keeps the exclusive `/work` lock and prevents root
/// recycling until the blocking worker finishes, while leaving the single CPU
/// lane free for other Python operations; resuming the worker completes
/// cleanup and allows safe root reuse.
///
/// # Panics
/// Panics when the single CPU lane is blocked during mount servicing, a queued
/// writer overtakes the cancelled mount job, the root recycles early, or
/// cleanup and reuse fail after resuming.
#[tokio::test]
async fn cancelled_mount_write_holds_workspace_and_frees_cpu_lane() {
    use futures_util::FutureExt as _;

    let limits = HostedLimits {
        monty_min_workers: 0,
        work_write_max_bytes: 128,
        scratch_max_bytes: 256,
        ..HostedLimits::default()
    };
    let scratch_dir = tempfile::tempdir().expect("scratch dir");
    let process = ProcessResources::new(NonZeroUsize::MIN, 16 << 30, 16 << 30);
    let scratch = process.scratch().clone();
    let pool = Workspaces::new(limits, &process, scratch_dir.path().to_owned());
    let sandbox = Sandbox::start(worker(), limits, &process)
        .await
        .expect("pool starts");
    assert_eq!(sandbox.runnable_turns(), 1);

    let workspace = Arc::new(pool.open_empty_for_test().expect("workspace opens"));
    let first_root = workspace
        .work_dir()
        .parent()
        .expect("workspace root")
        .to_path_buf();
    let mounts = workspace.mounts().expect("mounts");

    let (mut entered_rx, release_tx) = park_mount(&sandbox);
    let envelopes = Envelopes::default();
    let mut paused = Box::pin(sandbox.exec(
        DataTenantId::new_v7(),
        "from pathlib import Path\nPath('/work/a.txt').write_text('hello')".to_owned(),
        Vec::new(),
        mounts,
        far(),
        Some(&workspace),
        None,
        &envelopes,
    ));

    tokio::select! {
        _ = &mut paused => panic!("mount write ended before barrier"),
        entered = &mut entered_rx => entered.expect("blocking mount job entered"),
    }

    // Mount servicing holds no CPU lane: another Python operation runs on the
    // single effective CPU while the mount job is blocked.
    assert_eq!(sandbox.runnable_turns(), 1);
    let other = run(&sandbox, "def f():\n    return 7", "f", json!({}))
        .await
        .expect("other operation uses the free CPU lane");
    assert_eq!(other.value, json!(7));

    // Queue a replacement writer, then cancel the awaiting sandbox future.
    let mut queued_writer = Box::pin(workspace.writer());
    assert!(
        queued_writer.as_mut().now_or_never().is_none(),
        "writer queues behind active mount write"
    );
    drop(paused);
    assert!(
        queued_writer.as_mut().now_or_never().is_none(),
        "cancelled mount write still owns exclusive workspace access"
    );
    drop(queued_writer);

    // Drop our last handle to `workspace`: only the cancelled blocking mount
    // job still owns it, so its root cannot recycle and its 5-byte admission
    // stays charged.
    drop(workspace);
    assert_eq!(scratch.used(), 5, "admitted write stays charged");
    let separate = pool.open_empty_for_test().expect("fresh workspace opens");
    assert_ne!(
        separate.work_dir().parent().expect("root"),
        first_root,
        "paused cancelled workspace root must not recycle early"
    );

    // Release the blocking mount job: host I/O finishes, the owner drops, the
    // root empties into the free list, and scratch returns to zero.
    let returned = scratch.changed();
    tokio::pin!(returned);
    returned.as_mut().enable();
    release_tx.send(()).expect("release mount worker");
    tokio::time::timeout(Duration::from_secs(10), returned)
        .await
        .expect("workspace recycled");
    assert_eq!(scratch.used(), 0);

    // Keep `separate` alive so the free list holds only `first_root`.
    let reused = Arc::new(pool.open_empty_for_test().expect("reused workspace opens"));
    assert_eq!(
        reused.work_dir().parent().expect("root"),
        first_root,
        "cleaned root returns to the pool for reuse"
    );
    assert!(
        !reused.work_dir().join("a.txt").exists(),
        "recycled root is empty"
    );
    let reused_mounts = reused.mounts().expect("reused mounts");
    let (value, _) = sandbox
        .exec(
            DataTenantId::new_v7(),
            "from pathlib import Path\nPath('/work/ok.txt').write_text('ok')\nPath('/work/ok.txt').read_text()"
                .to_owned(),
            Vec::new(),
            reused_mounts,
            far(),
            Some(&reused),
            None,
            &envelopes,
        )
        .await
        .expect("reused workspace serves subsequent Python writes");
    assert_eq!(value.py_repr(), "'ok'");
    drop(separate);
}

/// Park the next real filesystem call after it acquires workspace access.
fn park_mount(
    sandbox: &Sandbox,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    sandbox.pause_next_mount_for_test(move || {
        entered_tx.send(()).expect("test awaits mount entry");
        release_rx.recv().expect("test releases mount worker");
    });

    (entered_rx, release_tx)
}

/// Python mutations serialize with native writers, while reads share access.
///
/// # Panics
/// Panics if a native replacement can race either operation or Python observes stale bytes.
#[tokio::test]
async fn python_mount_access_serializes_native_replacement() {
    use futures_util::FutureExt as _;
    let limits = HostedLimits::default();
    let process = roomy();
    let pool = Workspaces::new(limits, &process, std::env::temp_dir());
    let sandbox = Sandbox::start(worker(), limits, &process)
        .await
        .expect("sandbox");
    let workspace = Arc::new(pool.open_empty_for_test().expect("workspace"));
    let envelopes = Envelopes::default();
    sandbox
        .exec(
            DataTenantId::new_v7(),
            "from pathlib import Path\nPath('/work/a.txt').write_text('old')".to_owned(),
            Vec::new(),
            workspace.mounts().expect("mounts"),
            far(),
            Some(&workspace),
            None,
            &envelopes,
        )
        .await
        .expect("seed");
    for (code, shared, expected) in [
        (
            r"from pathlib import Path
p = Path('/work/b.txt')
Path('/work/a.txt').rename(p)
with open('/work/b.txt', 'a') as f:
    f.write('!')
before = p.read_text()
p.write_text('x')
before + p.read_text()",
            false,
            "'old!x'",
        ),
        (
            "from pathlib import Path\np = Path('/work/b.txt')\ns = p.read_text()\np.unlink()\ns",
            true,
            "'x'",
        ),
    ] {
        let (entered, release) = park_mount(&sandbox);
        let mut execution = Box::pin(sandbox.exec(
            DataTenantId::new_v7(),
            code.to_owned(),
            Vec::new(),
            workspace.mounts().expect("mounts"),
            far(),
            Some(&workspace),
            None,
            &envelopes,
        ));
        tokio::select! {
            _ = &mut execution => panic!("Python ended before mounted IO"),
            ready = entered => ready.expect("worker entered"),
        }
        assert_eq!(workspace.reader().now_or_never().is_some(), shared);
        assert!(workspace.writer().now_or_never().is_none());
        release.send(()).expect("resume IO");
        assert_eq!(
            execution.await.expect("Python completes").0.py_repr(),
            expected
        );
    }
    assert!(!workspace.work_dir().join("b.txt").exists());
    let _writer = workspace
        .writer()
        .now_or_never()
        .expect("native writer proceeds");
}

/// A serviced mounted read charges its parent-held reply graph to process
/// memory across the resume lane wait, frees workspace access before waiting,
/// releases its charge on delivery or cancellation independently of worker PID
/// telemetry, and stops busy without resuming Python when process memory
/// refuses the reply.
///
/// # Panics
/// Panics when workspace access stays blocked after mount I/O, reply memory is
/// uncharged or leaked on delivery or cancellation, refusal resumes Python, or
/// recovery fails after releasing holds.
#[tokio::test]
async fn mounted_reply_memory_follows_resume_and_cancellation() {
    use std::future::Future as _;
    use std::task::Poll;

    use futures_util::FutureExt as _;
    use monty_types::{MontyObject, unstable};
    use wyrd_runtime::resources::Workload;

    let limits = HostedLimits {
        monty_min_workers: 0,
        ..HostedLimits::default()
    };
    let scratch_dir = tempfile::tempdir().expect("scratch dir");
    let process = ProcessResources::new(NonZeroUsize::MIN, 16 << 30, 16 << 30);
    let memory = process.memory().clone();
    let lanes = process.workloads().lanes().clone();
    let sandbox = Sandbox::start(worker(), limits, &process)
        .await
        .expect("pool starts");
    assert_eq!(sandbox.runnable_turns(), 1);

    let payload: Vec<u8> = (0u8..251).cycle().take(64 * 1024).collect();
    let expected_value = MontyObject::bytes(payload.clone());
    let expected_reply = u64::try_from(unstable::graph_parts(&expected_value).0.decoded_size())
        .expect("reply footprint fits in u64");
    let workspace = Arc::new(
        Workspace::materialize(
            vec![Staged {
                path: "/inputs/blob.bin".to_owned(),
                bytes: payload,
                format: None,
                sources: std::collections::BTreeSet::new(),
            }],
            limits,
            ScratchRoot {
                dir: scratch_dir.path().to_owned(),
                ledger: process.scratch().clone(),
            },
        )
        .expect("workspace"),
    );

    let non_worker_bytes = || loop {
        let before = sandbox.worker_bytes();
        let used = memory.used();
        let after = sandbox.worker_bytes();
        if before == after {
            return used
                .checked_sub(after)
                .expect("process memory includes worker bytes");
        }
    };

    let envelopes = Envelopes::default();
    let read_code = "from pathlib import Path\nPath('/inputs/blob.bin').read_bytes()";
    let retained = u64::try_from(read_code.len()).expect("code length fits in u64");
    let blocker =
        process
            .workloads()
            .begin(Workload::Verification, Some(DataTenantId::new_v7()), None);

    let execute = |code: &str| {
        Box::pin(sandbox.exec(
            DataTenantId::new_v7(),
            code.to_owned(),
            Vec::new(),
            workspace.mounts().expect("mounts"),
            far(),
            Some(&workspace),
            None,
            &envelopes,
        ))
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        for cancel in [false, true] {
            let (entered, release) = park_mount(&sandbox);
            let mut exec = execute(read_code);
            tokio::select! {
                ended = &mut exec => panic!("read ended before mount entry: {ended:?}"),
                ready = entered => ready.expect("mount worker entered"),
            }
            let lane = lanes.acquire(blocker.context()).now_or_never().expect("CPU free during mount IO");
            release.send(()).expect("release mount worker");
            std::future::poll_fn(|cx| {
                if let Poll::Ready(ended) = exec.as_mut().poll(cx) {
                    panic!("read ended while CPU lane held: {ended:?}");
                }
                if lanes.waiting() == 1 { Poll::Ready(()) } else { Poll::Pending }
            }).await;
            assert!(workspace.writer().now_or_never().is_some(), "mount access returned before resume");
            assert_eq!(non_worker_bytes(), retained + expected_reply);
            if cancel {
                drop(exec);
                assert_eq!(lanes.waiting(), 0);
                drop(lane);
            } else {
                drop(lane);
                assert_eq!(exec.await.expect("read succeeds").0, expected_value);
            }
            assert_eq!(non_worker_bytes(), 0, "input and reply charges released");
        }

        // Leave less than the reply after admission. Python must not be
        // able to catch a process refusal or execute another statement.
        let (entered, release) = park_mount(&sandbox);
        let mut refused = execute("from pathlib import Path\ntry:\n    Path('/inputs/blob.bin').read_bytes()\nexcept Exception:\n    pass\nPath('/work/after_refusal.txt').write_text('continued')");
        tokio::select! {
            ended = &mut refused => panic!("read ended before mount entry: {ended:?}"),
            ready = entered => ready.expect("mount worker entered"),
        }
        let hold = memory.try_charge(memory.available() - 1).expect("reserve remaining capacity");
        release.send(()).expect("release mount worker");
        let outcome = refused.await;
        assert!(matches!(&outcome, Err(BlockError::Busy { reason }) if reason.contains("mounted Python result")), "{outcome:?}");
        assert!(!workspace.work_dir().join("after_refusal.txt").exists());
        assert_eq!(non_worker_bytes(), hold.bytes());
        drop(hold);
        assert_eq!(execute(read_code).await.expect("recovered read").0, expected_value);
        assert_eq!(lanes.waiting(),0);
        assert_eq!(non_worker_bytes(),0);
    }).await.expect("mount service, cancellation and retry settle");
}

/// A real launched `wyrd-server` process (without any overridden worker path)
/// self-spawns itself via `current_exe()` for hosted Python verification,
/// stops incremental small allocations with `MemoryError` when the live worker
/// budget is exceeded, and succeeds on a subsequent hosted verification.
///
/// # Panics
/// Panics when the server process fails to migrate, start, bootstrap, declare
/// Cards, enforce `MemoryError` on small allocations, or serve the follow-up
/// verification.
#[tokio::test]
async fn pg_launched_server_self_spawns_monty_worker_and_enforces_live_memory_budget() {
    use std::io::Write as _;
    use std::net::SocketAddr;

    use secrecy::{ExposeSecret as _, SecretString};
    use wyrd_client::WyrdClient;
    use wyrd_client::cards::Cards;
    use wyrd_client::config::ClientConfig;
    use wyrd_client::transport::HttpConfig;
    use wyrd_loader::{build_declaration_input, load};
    use wyrd_testing::{UnmigratedDatabase, built_wyrd_server_bin, reserve_loopback_addr};

    /// Kill and reap the launched `wyrd-server` process on scope exit.
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let database = UnmigratedDatabase::create()
        .await
        .expect("ephemeral database creates");
    let home = tempfile::tempdir().expect("server scratch dir");
    std::fs::create_dir(home.path().join("store")).expect("object store dir");
    let [http_addr, grpc_addr, peer_addr]: [SocketAddr; 3] =
        std::array::from_fn(|_| reserve_loopback_addr().expect("free loopback port"));
    let base_url = format!("http://{http_addr}");
    let server_bin = built_wyrd_server_bin();

    let build_cmd = || {
        let mut cmd = Command::new(&server_bin);
        cmd.current_dir(home.path())
            .stdin(Stdio::null())
            .env(
                "WYRD_DATABASE_URL",
                database.url().expect("database URL").expose_secret(),
            )
            .env_remove("WYRD_PLATFORM_DATABASE_URL")
            .env_remove("WYRD_CONFIG_PATH")
            .env("APP_ENV", "development")
            .env("WYRD_KMS_BACKEND", "memory")
            .env("WYRD_KMS_ACTIVE_KEY", "dev")
            .env("WYRD_PUBLIC_URL", &base_url)
            .env("WYRD_SERVER_BIND", http_addr.to_string())
            .env("WYRD_GRPC_BIND", grpc_addr.to_string())
            .env("WYRD_BIFROST_PEER_BIND_ADDR", peer_addr.to_string())
            .env("WYRD_METRICS_BIND", "127.0.0.1:0")
            .env("WYRD_VERIFICATION_MONTY_MEMORY_MIB", "16")
            .env(
                "WYRD_STORAGE_URL",
                format!("file://{}", home.path().join("store").display()),
            )
            .env("WYRD_BIFROST_DATA_DIR", home.path().join("bifrost"));
        cmd
    };

    let migrated = build_cmd()
        .arg("migrate")
        .output()
        .expect("wyrd-server migrate runs");
    assert!(
        migrated.status.success(),
        "migrate failed: {}",
        String::from_utf8_lossy(&migrated.stderr)
    );

    let log_file = std::fs::File::create(home.path().join("server.log")).expect("server log");
    let log_err = log_file.try_clone().expect("clone server log");
    let child = build_cmd()
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err))
        .spawn()
        .expect("wyrd-server spawns");
    let _guard = ChildGuard(child);

    let http = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(resp) = http.get(format!("{base_url}/readyz")).send().await
            && resp.status().is_success()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "wyrd-server never became ready: {}",
            std::fs::read_to_string(home.path().join("server.log")).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let mut setup_child = build_cmd()
        .args([
            "setup",
            "--server",
            &base_url,
            "--tenant",
            "acme",
            "--admin-username",
            "acme-admin",
            "--admin-password-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("wyrd-server setup spawns");
    setup_child
        .stdin
        .take()
        .expect("setup stdin")
        .write_all(b"acme-admin-local\n")
        .expect("write admin password");
    let setup_out = setup_child.wait_with_output().expect("setup waits");
    assert!(
        setup_out.status.success(),
        "setup failed: {}",
        String::from_utf8_lossy(&setup_out.stderr)
    );
    let setup_stdout = String::from_utf8_lossy(&setup_out.stdout);
    let api_key = setup_stdout
        .lines()
        .find_map(|line| line.strip_prefix("admin_credential: "))
        .expect("setup printed admin_credential")
        .trim()
        .to_owned();

    let token_resp: Value = http
        .post(format!("{base_url}/auth/token"))
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", api_key.as_str()),
            ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
        ])
        .send()
        .await
        .expect("token exchange request")
        .error_for_status()
        .expect("token exchange ok")
        .json()
        .await
        .expect("token exchange json");
    let jwt = token_resp["access_token"]
        .as_str()
        .expect("access_token present")
        .to_owned();

    let client = WyrdClient::with_config(ClientConfig {
        http: HttpConfig {
            base_url: base_url.clone(),
            ..HttpConfig::default()
        },
        credential: Some(SecretString::from(api_key.clone())),
        ..ClientConfig::default()
    })
    .expect("SDK client builds");
    let cards = Cards::connect_with(&client).await.expect("cards connect");

    let card_dir = tempfile::tempdir().expect("card yaml dir");
    let declare_yaml = |filename: &str, yaml: &str| {
        let path = card_dir.path().join(filename);
        std::fs::write(&path, yaml).expect("write card yaml");
        build_declaration_input(load(&path).expect("load card yaml")).expect("declaration input")
    };

    let service_uid = cards
        .declare(&declare_yaml(
            "service.yaml",
            "apiVersion: wyrd/v1\nkind: Service\nmetadata:\n  name: self-spawn-svc\n  version: 1.0.0\nspec:\n  description: self-spawn test subject\n",
        ))
        .await
        .expect("Service declares")
        .root
        .uid
        .expect("Service uid");

    let oom_uid = cards
        .declare(&declare_yaml(
            "oom-verifier.yaml",
            r"apiVersion: wyrd/v1
kind: Verifier
metadata:
  name: self-spawn-oom
  version: 1.0.0
spec:
  inputs: {}
  steps:
    - id: grow
      action:
        kind: code
        entrypoint: f
        source:
          inline: |
            def f():
                xs = []
                while True:
                    xs.append('x' * 4096)
        inputs: {}
      requirements:
        - id: grow-ok
          statement: The code returns 1.
          check:
            kind: assert
            path: steps.grow.output
            operator: equals
            expected: 1
",
        ))
        .await
        .expect("OOM Verifier declares")
        .root
        .uid
        .expect("OOM Verifier uid");

    let ok_uid = cards
        .declare(&declare_yaml(
            "ok-verifier.yaml",
            r"apiVersion: wyrd/v1
kind: Verifier
metadata:
  name: self-spawn-ok
  version: 1.0.0
spec:
  inputs: {}
  steps:
    - id: answer
      action:
        kind: code
        entrypoint: f
        source:
          inline: |
            def f():
                return 1
        inputs: {}
      requirements:
        - id: answer-ok
          statement: The code returns 1.
          check:
            kind: assert
            path: steps.answer.output
            operator: equals
            expected: 1
",
        ))
        .await
        .expect("OK Verifier declares")
        .root
        .uid
        .expect("OK Verifier uid");

    // 1. Small allocations must trip the live worker allocator budget with MemoryError.
    let oom_exec: Value = http
        .post(format!("{base_url}/v1/tenants/acme/verification/execute"))
        .header("x-wyrd-access-token", format!("Bearer {jwt}"))
        .json(&json!({
            "verifier_card_uid": oom_uid,
            "card_uid": service_uid,
            "inputs": {}
        }))
        .send()
        .await
        .expect("oom execute request")
        .json()
        .await
        .expect("oom execute json");
    let oom_rendered = oom_exec.to_string();
    assert!(
        oom_rendered.contains("MemoryError"),
        "expected small allocations to fail with MemoryError on self-spawned worker, got: {oom_rendered}"
    );

    // 2. Subsequent hosted verification must still succeed on the same server.
    let ok_exec: Value = http
        .post(format!("{base_url}/v1/tenants/acme/verification/execute"))
        .header("x-wyrd-access-token", format!("Bearer {jwt}"))
        .json(&json!({
            "verifier_card_uid": ok_uid,
            "card_uid": service_uid,
            "inputs": {}
        }))
        .send()
        .await
        .expect("ok execute request")
        .error_for_status()
        .expect("ok execute HTTP status")
        .json()
        .await
        .expect("ok execute json");
    assert_eq!(
        ok_exec["outcome"]["verdict"],
        json!("passed"),
        "subsequent hosted verification must pass after worker OOM: {ok_exec}"
    );
    assert_eq!(
        ok_exec["outcome"]["requirements"][0]["actual"],
        json!(1),
        "subsequent hosted verification must return 1: {ok_exec}"
    );
}
