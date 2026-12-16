//! Workspace admission, which opens through the execution's evidence
//! reader and therefore the shared Postgres fixture.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use futures_util::FutureExt;
use serde_json::json;
use vala_verify::blocks::{CallInput, CallValue};

use super::super::tools::pg_tests::with_workspace;
use super::tests::{busy_stop, following};
use super::*;
use crate::test_support::{test_caller, test_state};

/// Process resources of `memory` and `scratch` bytes on one CPU.
fn process(memory: u64, scratch: u64) -> ProcessResources {
    ProcessResources::new(NonZeroUsize::MIN, memory, scratch)
}

/// One JSON input of about 60 KiB at `/inputs/a.txt`.
fn large_input() -> BTreeMap<String, CallInput> {
    BTreeMap::from([(
        "/inputs/a.txt".to_owned(),
        CallInput {
            value: CallValue::Json(json!("line\n".repeat(10_000)).into()),
            sources: BTreeSet::new(),
        },
    )])
}

/// An open workspace lives under its scratch root and charges process
/// scratch, not memory, once its inputs are written; dropping it empties
/// the directory, then returns the charge, and the next open reuses the
/// emptied directory with none of the earlier files.
///
/// # Panics
/// Panics when the directory is misplaced, keeps a file past the drop or is
/// not reused, or a charge is wrong.
#[test]
fn workspace_cleans_up_on_drop() {
    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits::default();
        let process = process(1 << 30, 1 << 30);
        let root = tempfile::tempdir().expect("scratch root");
        let evidence = TenantEvidence::new(
            test_state().await,
            test_caller([]),
            limits,
            process.memory().clone(),
            crate::verification::hosted::index::CitationIndex::unbounded(),
        );
        let workspaces = Workspaces::new(limits, &process, root.path().to_owned());
        let files = BTreeMap::from([(
            "/inputs/a.json".to_owned(),
            CallInput {
                value: CallValue::Json(json!({"a": 1}).into()),
                sources: BTreeSet::new(),
            },
        )]);

        let workspace = workspaces.open(&files, &evidence).await.expect("opens");
        let dir = workspace.inputs_dir();
        assert_eq!(
            std::fs::read(dir.join("a.json")).expect("input"),
            serde_json::to_vec_pretty(&json!({"a": 1})).expect("encodes"),
            "the JSON input is placed as its pretty encoding"
        );
        assert_eq!(
            std::fs::read_dir(dir.with_file_name("staging"))
                .expect("staging")
                .count(),
            0,
            "a JSON input leaves no staging file"
        );
        assert!(dir.starts_with(root.path()), "{}", dir.display());
        assert_eq!(process.memory().used(), 0, "staged bytes end once written");
        let written = std::fs::metadata(dir.join("a.json")).expect("input").len();
        assert_eq!(process.scratch().used(), written);
        let work = workspace.work_dir();
        std::fs::create_dir(work.join("nested")).expect("a code-made directory");
        std::fs::write(work.join("nested/out.txt"), b"x").expect("a code-made file");

        let returned = process.scratch().changed();
        let mut returned = std::pin::pin!(returned);
        returned.as_mut().enable();
        drop(workspace);
        tokio::time::timeout(std::time::Duration::from_secs(10), returned)
            .await
            .expect("the charge returns once the directory is emptied");
        assert_eq!(process.scratch().used(), 0);
        for empty in [&dir, &work] {
            assert_eq!(
                std::fs::read_dir(empty).expect("kept").count(),
                0,
                "{}",
                empty.display()
            );
        }

        let reused = workspaces
            .open(&BTreeMap::new(), &evidence)
            .await
            .expect("reopens");
        assert_eq!(reused.inputs_dir(), dir, "the emptied directory is reused");
    });
}

/// Dropping `open` while its blocking materialization waits or runs leaks no
/// charge: once the task finishes, its workspace drops and every byte comes
/// back.
///
/// # Panics
/// Panics when the runtime cannot build, the first poll completes, or a
/// charge never returns.
#[test]
fn cancelled_open_returns_its_charges() {
    let limits = HostedLimits::default();
    let process = process(1 << 30, 1 << 30);
    let root = tempfile::tempdir().expect("scratch root");
    let state = wyrd_runtime::runtime().block_on(test_state());
    let evidence = TenantEvidence::new(
        state,
        test_caller([]),
        limits,
        process.memory().clone(),
        crate::verification::hosted::index::CitationIndex::unbounded(),
    );
    let workspaces = Workspaces::new(limits, &process, root.path().to_owned());
    let files = large_input();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .max_blocking_threads(1)
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (started, on_start) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started.send(());
            held.recv()
        });
        on_start.await.expect("blocker starts");

        let mut open = Box::pin(workspaces.open(&files, &evidence));
        if let Some(ready) = (&mut open).now_or_never() {
            panic!(
                "open completed on its first poll while blocking pool was held: {:?}",
                ready.map(drop)
            );
        }
        assert!(
            process.memory().used() > 0 && process.scratch().used() > 0,
            "open holds memory and scratch charges while materializing"
        );
        drop(open);

        release.send(()).expect("release");
        blocker.await.expect("blocker").expect("released");

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let changed = process.scratch().changed();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if process.scratch().used() == 0 && process.memory().used() == 0 {
                    return;
                }
                changed.await;
            }
        })
        .await
        .expect("the cancelled open's charges return");
        assert_eq!(std::fs::read_dir(root.path()).expect("root").count(), 0);
    });
}

/// Inputs that process memory cannot stage are refused busy at once.
///
/// # Panics
/// Panics when the open waits or is not refused busy, or leaves a charge.
#[test]
fn workspace_inputs_beyond_process_memory_are_busy() {
    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits::default();
        let process = process(1024, 1 << 30);
        let root = tempfile::tempdir().expect("scratch root");
        let evidence = TenantEvidence::new(
            test_state().await,
            test_caller([]),
            limits,
            process.memory().clone(),
            crate::verification::hosted::index::CitationIndex::unbounded(),
        );
        let workspaces = Workspaces::new(limits, &process, root.path().to_owned());

        let refused = workspaces
            .open(&large_input(), &evidence)
            .now_or_never()
            .expect("admission never waits");

        assert!(
            matches!(&refused, Err(BlockError::Busy { reason }) if reason.contains("memory")),
            "{:?}",
            refused.map(drop)
        );
        assert_eq!(process.memory().used(), 0);
    });
}

/// Inputs that process scratch cannot hold are refused busy, and the
/// partial workspace is removed with its charge.
///
/// # Panics
/// Panics when the open is not refused busy or leaves files or a charge.
#[test]
fn workspace_inputs_beyond_process_scratch_are_busy() {
    wyrd_runtime::runtime().block_on(async {
        let limits = HostedLimits::default();
        let process = process(1 << 30, 1024);
        let root = tempfile::tempdir().expect("scratch root");
        let evidence = TenantEvidence::new(
            test_state().await,
            test_caller([]),
            limits,
            process.memory().clone(),
            crate::verification::hosted::index::CitationIndex::unbounded(),
        );
        let workspaces = Workspaces::new(limits, &process, root.path().to_owned());

        let refused = workspaces.open(&large_input(), &evidence).await;

        assert!(
            matches!(&refused, Err(BlockError::Busy { reason }) if reason.contains("scratch")),
            "{:?}",
            refused.map(drop)
        );
        assert_eq!(process.scratch().used(), 0);
        assert_eq!(process.memory().used(), 0);
        assert_eq!(std::fs::read_dir(root.path()).expect("root").count(), 0);
    });
}

/// Records the name of every span opened under it.
struct SpanNames(std::sync::Arc<std::sync::Mutex<Vec<&'static str>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SpanNames {
    /// Record the new span's name.
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _: &tracing::span::Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(attrs.metadata().name());
    }
}

/// An open is profiled under the engine phase as its own
/// `verification.workspace.open` span and a `verification.workspace.install`
/// span for the blocking placement pass, so a benchmark profile attributes
/// staging time to the workspace.
///
/// # Panics
/// Panics when the open fails or either span is missing.
#[test]
fn workspace_open_is_profiled_as_its_own_spans() {
    use tracing_subscriber::layer::SubscriberExt as _;

    let names = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(SpanNames(std::sync::Arc::clone(&names)));
    tracing::subscriber::with_default(subscriber, || {
        wyrd_runtime::runtime().block_on(async {
            let limits = HostedLimits::default();
            let process = process(1 << 30, 1 << 30);
            let root = tempfile::tempdir().expect("scratch root");
            let evidence = TenantEvidence::new(
                test_state().await,
                test_caller([]),
                limits,
                process.memory().clone(),
                crate::verification::hosted::index::CitationIndex::unbounded(),
            );
            let workspaces = Workspaces::new(limits, &process, root.path().to_owned());
            workspaces
                .open(&large_input(), &evidence)
                .await
                .expect("opens");
        });
    });
    let names = names
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for span in [
        "verification.workspace.open",
        "verification.workspace.install",
    ] {
        assert!(names.contains(&span), "{span} is opened: {names:?}");
    }
}

tokio::task_local! {
    /// Headroom left specifically for emission after JSON decoding has ended.
    static EMISSION_ROOM: (ByteLedger, u64);
}

/// Hold the rest of the process ledger through the scoped read only.
///
/// # Panics
/// Panics if the fixture cannot leave the requested room.
pub(super) fn pressure_after_projection() -> Option<ByteCharge> {
    EMISSION_ROOM
        .try_with(|(memory, room)| {
            memory
                .try_charge(memory.available() - room)
                .expect("emission headroom")
        })
        .ok()
}

/// Cancel a hosted judge after it shows one JSON leaf, keeping one reader
/// alive to measure the reservation across the attempt boundary.
///
/// # Panics
/// Panics if the displayed leaf differs, lacks a reference or costs nothing.
fn cancelled_read(
    process: &ProcessResources,
    passage: bool,
    text: &str,
) -> (EvidenceReferences, String, u64) {
    with_workspace(
        process,
        passage,
        json!({"line":text}),
        |workspace, references, memory| {
            let before = memory.used();
            let read = workspace
                .read_evidence("/inputs/policy.json", 0, references)
                .expect("one leaf");
            assert_eq!(read["units"].as_array().expect("units").len(), 1);
            let unit = &read["units"][0];
            assert_eq!(unit["text"], text);
            assert_eq!(unit["source"]["quote"], Value::Null);
            let held = memory.used() - before;
            assert!(held > 0);
            let reader = references.clone();
            let id = unit["reference"].as_str().expect("delivered ID").to_owned();
            let resolved = reader.resolve(&id).expect("issued leaf");
            assert_eq!(
                resolved.locator,
                Some(Locator::JsonPointer("/line".to_owned()))
            );
            assert_eq!(memory.used(), before + held);
            (reader, id, held)
        },
    )
}

/// A default hosted judge releases its workspace charge at cancellation
/// even when the reader survives.
///
/// # Panics
/// Panics if the source reservation outlives the workspace.
#[test]
fn source_judge_releases_workspace_charges_on_cancellation() {
    let process = process(1 << 30, 1 << 30);
    let (reader, _, _) = cancelled_read(&process, false, "refund within 30 days");
    assert_eq!(process.memory().used(), 0);
    drop(reader);
}

/// Relative to one short leaf, an equally located UTF-8 passage holds exactly
/// the extra bytes shown, even while multiple readers share its registry.
///
/// # Panics
/// Panics if one leaf is split, omitted, uncharged or charged more than once.
#[test]
fn passage_read_charges_displayed_utf8_once() {
    let process = process(1 << 30, 1 << 30);
    let retained = |text: &str| {
        let (reader, _, held) = cancelled_read(&process, true, text);
        drop(reader);
        assert_eq!(process.memory().used(), 0);
        held
    };
    let long = "𐍈".repeat(1000);
    assert_eq!(retained(&long) - retained("x"), (long.len() - 1) as u64);
}

/// A cancelled attempt cannot reclaim evidence still visible to an in-flight
/// reader. A retry gets its own IDs and returns only its own reservation.
///
/// # Panics
/// Panics on premature release, a stale ID resolving, or a leaked charge.
#[test]
fn cancelled_passage_read_stays_charged_until_last_reader() {
    let process = process(1 << 30, 1 << 30);
    let memory = process.memory();
    let start = || cancelled_read(&process, true, "refund within 30 days");
    let (reader, id, held) = start();
    assert!(reader.resolve(&id).is_some());
    assert_eq!(memory.used(), held, "surviving reader owns its evidence");
    let (fresh, new_id, _) = start();
    assert_eq!(fresh.resolve(&id), None);
    assert_eq!(reader.resolve(&new_id), None);
    assert_eq!(fresh.resolve(&new_id), reader.resolve(&id));
    assert_eq!(memory.used(), 2 * held);
    drop(fresh);
    assert_eq!(memory.used(), held);
    drop(reader);
    assert_eq!(memory.used(), 0);
}

/// Once the original is projected, room for a short reference cannot
/// authorize copying or publishing a longer displayed leaf.
///
/// # Panics
/// Panics on a failed projection control, a premature payload allocation,
/// an undelivered ID, or a retry that cannot return exactly the shown leaf.
#[test]
fn workspace_reserves_displayed_bytes_before_copying_or_issuing() {
    use crate::test_support::CountingAllocator;

    let process = process(1 << 30, 1 << 30);
    let path = "/inputs/policy.json";
    let passage = "𐍈".repeat(1000);
    with_workspace(
        &process,
        true,
        json!({"line":passage}),
        |workspace, references, memory| {
            let before = memory.used();
            let first = workspace
                .read_evidence("/inputs/short.json", 0, references)
                .expect("short leaf");
            let prior = first["units"][0]["reference"]
                .as_str()
                .expect("delivered ID");
            let next = following(prior);
            let baseline = memory.used();
            let short = baseline - before;
            let room = passage.len() as u64 - 1;
            assert!(short > 0 && short <= room);
            let (units, projection) = CountingAllocator::measure(|| workspace.evidence(path));
            let units = units.expect("projection fits");
            assert_eq!(units.first().expect("leaf").1, passage);
            let (copy, copied) = CountingAllocator::measure(|| passage.clone());
            assert_eq!(copy, passage);
            assert!(copied >= passage.len());
            drop((copy, units));
            assert_eq!(memory.used(), baseline);

            let (refused, allocated) = EMISSION_ROOM.sync_scope((memory.clone(), room), || {
                CountingAllocator::measure(|| workspace.read_evidence(path, 0, references))
            });
            assert!(allocated >= projection, "missing projection");
            assert!(
                allocated - projection < passage.len(),
                "copied before admission: {} bytes beyond projection",
                allocated - projection
            );
            assert!(busy_stop(&refused, "memory"), "expected a memory refusal");
            assert_eq!(memory.used(), baseline, "refusal leaked a charge");
            assert_eq!(references.resolve(&next), None, "undelivered leaf");
            assert!(references.resolve(prior).is_some());

            let (delivered, fitting) =
                CountingAllocator::measure(|| workspace.read_evidence(path, 0, references));
            let delivered = delivered.expect("the refunded room admits the passage");
            assert!(
                fitting >= projection + passage.len(),
                "missing payload allocation"
            );
            let unit = &delivered["units"][0];
            assert_eq!(unit["text"], passage);
            let id = unit["reference"].as_str().expect("delivered ID");
            let resolved = references.resolve(id).expect("issued passage");
            assert_eq!(
                resolved.locator,
                Some(Locator::JsonPointer("/line".to_owned()))
            );
            assert!(memory.used() >= baseline + passage.len() as u64);
        },
    );
    assert_eq!(process.memory().used(), 0);
}
