//! What reading a history back holds in memory, whatever is stored beside it.

use std::borrow::Cow;
use std::time::Duration;

use serde_json::json;
use vala_verify::{HistoryFrames as _, StateError};
use vala_verify_history::{Candidate, Chain, Extent, FRAME_BYTES, Fact, Facts, Frame, HistoryKey};
use wyrd_runtime::resources::ByteLedger;
use wyrd_testing::server_journeys::github_pr::expire_receipts;

use super::{HISTORY, Site, agent_turn};

/// What a claim may hold while it recovers any history here: far less than
/// what is stored, and enough for one read's window and two copies of the
/// selected 2 MiB, its frames and the state folded from them.
const BUDGET: u64 = 8 * 1024 * 1024;

/// A valid successor of `parent` holding one session turn of `length` bytes.
///
/// # Panics
/// Panics when the turn or the revision does not fit.
pub(super) fn long(parent: &Chain, session: &str, length: usize) -> Candidate {
    let mut facts = Facts::new(&ByteLedger::new(u64::MAX));
    let turn = Fact::Turn {
        session: Cow::Borrowed(session),
        turn: Cow::Owned(json!("x".repeat(length))),
    };
    assert!(facts.capture_if(&turn, |_, _| true));
    parent.next(facts).expect("a successor revision")
}

/// A claim recovers a small selected history stored among more than 32 MiB of
/// repeated and losing frames within the same few MiB it needs without them,
/// and gives every byte back with the history. A read abandoned part way
/// gives back its window, while each frame its caller still holds stays
/// charged until that frame is dropped; one without room for them defers. A
/// worker then resumes that same history.
///
/// # Panics
/// Panics when recovery needs memory for what was not selected, keeps any,
/// ends the execution over pressure, or does not find the selected history.
#[tokio::test(flavor = "multi_thread")]
async fn a_history_is_recovered_in_memory_its_losers_do_not_change() {
    let site = Site::start(agent_turn).await;
    let execution = site.submit_to(&site.assertion).await;
    let row = site.row(execution).await;
    let key = HistoryKey {
        tenant: site.server.data_tenant_id(),
        execution,
        admission_at: row.admission_at,
    };
    let mut parents = vec![site.folded(execution, row.selected()).await.chain];
    let mut selected = Vec::new();
    for revision in 1..=4 {
        let next = long(&parents[parents.len() - 1], "kept", FRAME_BYTES * 2);
        assert_eq!(next.pointer().revision, revision);
        selected.extend(next.frames().map(Frame::into_owned));
        parents.push(next.chain());
    }
    let end = parents.pop().expect("the last revision").selected();
    site.store(&selected).await;
    site.repoint(execution, end).await;

    // The same read beside its chain alone and beside everything else.
    let recovered = async || {
        let memory = ByteLedger::new(BUDGET);
        let read = site.history_within(key, memory.clone()).await;
        let history = read.recover(end).await.expect("it fits the budget");
        assert_eq!(history.chain.selected(), end);
        assert_eq!(history.state.agent_sessions["kept"].len(), 4);
        assert_eq!(history.state.agent_sessions.len(), 1, "a loser is followed");
        assert!(memory.used() > 0, "the held history is charged");
        drop(history);
        assert_eq!(memory.used(), 0, "a dropped history keeps memory");
        memory.peak()
    };
    let alone = recovered().await;
    expire_receipts(&site.server, &[HISTORY]).await;
    site.store(&selected).await;
    for loser in 0..12 {
        let parent = &parents[loser % parents.len()];
        let lost = long(parent, &format!("lost-{loser}"), 3 * 1024 * 1024);
        site.store(&lost.frames().collect::<Vec<_>>()).await;
    }
    let stored = site.history(execution).await;
    let stored = stored.frames(end.revision).await.expect("it reads");
    let physical: usize = stored.iter().map(|frame| frame.bytes.len()).sum();
    let chosen: usize = selected.iter().map(|frame| frame.bytes.len()).sum();
    assert!(
        (physical - chosen) as u64 > Extent::LIMIT.bytes,
        "the read passes over {physical} bytes to find {chosen}"
    );
    let first = selected[0].id();
    let copies = stored.iter().filter(|frame| frame.id() == first).count();
    assert_eq!(copies, 2, "the selected frames are stored twice");
    drop(stored);
    let among = recovered().await;
    // The peak varies with how many of the read's few frames in flight are
    // decoded at once, never with what is stored.
    assert!(
        among <= alone + 2 * FRAME_BYTES as u64,
        "{among} bytes were held where {alone} are enough"
    );

    let memory = ByteLedger::new(BUDGET);
    let mut read = site
        .history_within(key, memory.clone())
        .await
        .read(end.revision);
    let first = read.next().await.expect("it reads").expect("a frame");
    let second = read.next().await.expect("it reads").expect("a frame");
    let held = (first.bytes.len() + second.bytes.len()) as u64;
    assert!(
        memory.used() > held,
        "the frames and the window they came from are charged"
    );
    drop(read);
    assert_eq!(
        memory.used(),
        held,
        "an abandoned read keeps its window or a held frame lost its charge"
    );
    let left = second.bytes.len() as u64;
    drop(first);
    assert_eq!(memory.used(), left, "only the dropped frame is given back");
    drop(second);
    assert_eq!(memory.used(), 0, "a drained read keeps memory");

    let small = ByteLedger::new(FRAME_BYTES as u64);
    let refused = site.history_within(key, small.clone()).await;
    assert!(matches!(refused.recover(end).await, Err(StateError::Busy)));
    assert_eq!(small.used(), 0, "a refused read keeps memory");

    // The process has no memory for the read, so the claim only defers.
    let process = site.server.state().resources.memory().clone();
    let calls = site.calls().await;
    let taken = process
        .try_charge(process.available().saturating_sub(FRAME_BYTES as u64))
        .expect("process memory is taken");
    let worker = site.worker();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let waiting = site.row(execution).await;
    assert!(
        matches!(waiting.status.as_str(), "pending" | "retrying" | "running"),
        "pressure ended the execution: {waiting:?}"
    );
    assert_eq!(waiting.selected(), end, "nothing is recorded");
    drop(taken);
    let done = site.until(execution, |row| row.status == "completed").await;
    assert_eq!(done.attempts, 1, "a deferral spends no attempt");
    assert_eq!(site.calls().await, calls, "no model judges an assertion");
    worker.stop().await;
    site.server.shutdown().await.expect("the server stops");
}
