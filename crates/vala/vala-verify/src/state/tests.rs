//! A claim's live state over the in-memory host, whose storage holds each
//! revision until the test releases it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::DateTime;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use vala_verify_agent::SessionState as _;
use vala_verify_eval::Checkpoints as _;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::ids::{EvidenceId, ExecutionId, SlotName};
use wyrd_spec::storage::StoredObjectRef;
use wyrd_spec::verification::execution::{
    ExecutedOutcome, InputWait, InvocationSettlement, Producer, Publication, PublicationContent,
    PublicationFile, PublicationKind, PublicationManifest, StepResult, StepStatus,
};
use wyrd_spec::verification::state::{ApprovalOccurrence, ControlRecord};
use wyrd_spec::verification::{
    PublicationName, TaskId, VerificationError, VerificationExecutionStatus, VerificationVerdict,
};

use super::{
    Decision, HistoryRecording, PublicationAcceptance, PublicationBudget, PublicationCall,
    PublicationLimit, RunState, StateError, approval_id,
};
use crate::progress::tests::Admitted;

/// A step's task ID.
///
/// # Panics
/// Panics when `name` is not a task ID.
fn task(name: &str) -> TaskId {
    TaskId::new(name).expect("task id")
}

/// The settlement of `step`'s action, which succeeded on `attempt`.
pub(crate) fn succeeded(step: &str, attempt: u32) -> InvocationSettlement {
    InvocationSettlement::Action {
        result: Box::new(StepResult {
            id: task(step),
            status: StepStatus::Succeeded,
            output: None,
            attempts: attempt,
            duration_ms: 0,
            reason: None,
            provenance: None,
            tool_calls: Vec::new(),
        }),
        sources: BTreeSet::new(),
    }
}

/// Waits until `execution`'s storage holds a new write.
///
/// # Panics
/// Panics when none arrives within ten seconds.
async fn arrived(execution: &Admitted) {
    let arrived = execution.history().appends.arrived.notified();
    tokio::time::timeout(Duration::from_secs(10), arrived)
        .await
        .expect("a revision reaches storage");
}

/// Answer `execution`'s next `count` writes.
fn release(execution: &Admitted, count: usize) {
    let appends = &execution.history().appends;
    appends.release.add_permits(count);
}

/// Whether polling `future` once leaves it pending.
async fn pending<F: Future + Unpin>(future: &mut F) -> bool {
    tokio::time::timeout(Duration::ZERO, future).await.is_err()
}

/// Waits for `state`'s outcome of [`RunState::persisted`].
///
/// # Errors
/// Returns the outcome's own [`StateError`].
///
/// # Panics
/// Panics when it does not settle within ten seconds.
async fn settled<W: HistoryRecording>(state: &RunState<W>) -> Result<(), StateError> {
    tokio::time::timeout(Duration::from_secs(10), state.persisted())
        .await
        .expect("persistence settles")
}

/// Proves an approval occurrence keeps its id across attempts and that
/// another step, fanout item, repeat iteration, or execution never shares
/// it, including item zero against no fanout.
///
/// # Panics
/// Panics when two distinct occurrences share an id or one occurrence
/// derives two.
#[test]
fn each_approval_occurrence_has_its_own_stable_id() {
    let execution = ExecutionId::new_v7();
    let at = |step: &str, item: Option<u32>, iteration: Option<u32>| ApprovalOccurrence {
        step: task(step),
        item,
        iteration,
        message: "Ship?".to_owned(),
    };
    let occurrences = [
        at("sign-off", None, None),
        at("sign-off", Some(0), None),
        at("sign-off", Some(1), None),
        at("sign-off", None, Some(0)),
        at("sign-off", Some(0), Some(1)),
        at("review", None, None),
    ];
    let ids: BTreeSet<_> = occurrences
        .iter()
        .map(|occurrence| approval_id(execution, occurrence))
        .collect();
    assert_eq!(
        ids.len(),
        occurrences.len(),
        "every occurrence has its own id"
    );
    assert_eq!(
        approval_id(execution, &occurrences[0]),
        approval_id(execution, &occurrences[0]),
        "an occurrence keeps its id across attempts"
    );
    assert_ne!(
        approval_id(execution, &occurrences[0]),
        approval_id(ExecutionId::new_v7(), &occurrences[0]),
        "another execution never shares an occurrence id"
    );
}

/// Proves a claim resumes exactly what the last one persisted and its next
/// revision extends it: attempts and their spend, settlements in commit
/// order, the frozen fanout, the approval occurrence and the execution's
/// identity all survive, and a recorded decision cannot be made differently.
///
/// # Panics
/// Panics when recovered progress is lost, repeated, reordered, or replaced.
#[tokio::test]
async fn a_recovered_claim_extends_the_progress_it_restored() {
    let execution = Admitted::new();
    let (first, _lease) = execution.claim();
    let (extract, review) = (task("extract"), task("review"));
    let items = |values: &[i64]| ControlRecord::Items {
        step: task("each"),
        items: values.iter().map(|value| json!(value)).collect(),
    };
    let approval = ApprovalOccurrence {
        step: task("sign-off"),
        item: None,
        iteration: None,
        message: "Ship?".to_owned(),
    };
    let interrupted = Producer::plain(&review, 1);
    first.begin(&interrupted).expect("review begins");
    first.spent(&interrupted, 3);
    let extracted = Producer::plain(&extract, 1);
    first.begin(&extracted).expect("extract begins");
    first
        .settle(&extracted, succeeded("extract", 1).into())
        .expect("extract settles");
    first.control(&items(&[1, 2])).expect("the fanout freezes");
    first.reached(&approval).expect("the approval is reached");
    settled(&first).await.expect("the first claim persists");

    drop(first);

    let before = execution.stored().state;
    assert_eq!(before.invocations[0].tool_calls_spent, 3);
    execution.queue.expire();
    let revision = execution.selected().revision;
    let (next, _lease) = execution.claim();
    next.control(&items(&[1, 2]))
        .expect("the same fanout replays");
    assert!(
        next.control(&items(&[9])).is_err(),
        "a frozen fanout cannot change"
    );
    next.reached(&approval).expect("the same approval replays");
    let retried = Producer::plain(&review, 2);
    next.begin(&retried).expect("review begins again");
    next.settle(&retried, succeeded("review", 2).into())
        .expect("review settles");
    settled(&next).await.expect("the next claim persists");

    assert!(execution.selected().revision > revision);
    let after = execution.stored().state;
    assert_eq!(
        after.invocations[..2],
        before.invocations[..],
        "attempts, spend and settlements are kept in order"
    );
    let added = &after.invocations[2..];
    assert_eq!(added.len(), 1);
    assert_eq!((&added[0].producer, added[0].sequence), (&retried, 3));
    assert_eq!(added[0].settlement, Some(succeeded("review", 2)));
    assert_eq!(after.controls, [items(&[1, 2])]);
    assert_eq!(after.approvals, before.approvals);
    assert_eq!(after.approvals.len(), 1);
    assert_eq!(after.identity, before.identity);
    assert!(after.identity.is_some());
}

/// Proves an attempt begins and settles from memory while storage holds
/// every revision, and only an explicit flush waits for storage.
///
/// # Panics
/// Panics when a transition is not recorded at once or the flush
/// completes while its revision is held.
#[tokio::test]
async fn transitions_complete_while_persistence_is_held() {
    let execution = Admitted::held();
    let (state, _lease) = execution.claim();
    let producer = Producer::plain(&task("factual-check"), 1);
    state.begin(&producer).expect("begin is recorded");
    arrived(&execution).await;
    let settled = succeeded("factual-check", 1);
    state
        .settle(&producer, settled.clone().into())
        .expect("the settlement is recorded");
    assert_eq!(state.snapshot().invocations[0].settlement, Some(settled));
    let mut flush = Box::pin(state.persisted());
    assert!(
        pending(&mut flush).await,
        "only an explicit flush waits for storage"
    );
}

/// Proves a cancelled persistence waiter neither retracts a change nor
/// strands another waiter, which returns only once the last change made
/// before it is selected.
///
/// # Panics
/// Panics when a waiter returns early, never returns, or a change is lost.
#[tokio::test]
async fn a_cancelled_waiter_strands_no_other() {
    let execution = Admitted::held();
    let (state, _lease) = execution.claim();
    let begin = |name| state.begin(&Producer::plain(&task(name), 1));
    begin("factual-check").expect("recorded");
    arrived(&execution).await;
    let mut cancelled = Box::pin(state.persisted());
    assert!(pending(&mut cancelled).await, "revision 1 is held");
    drop(cancelled);
    begin("sensitive-check").expect("a sibling records while a revision is held");

    let mut waiter = Box::pin(state.persisted());
    release(&execution, 1);
    arrived(&execution).await;
    assert!(
        pending(&mut waiter).await,
        "revision 1 does not hold the sibling"
    );
    release(&execution, 1);
    tokio::time::timeout(Duration::from_secs(10), waiter)
        .await
        .expect("persistence settles")
        .expect("revision 2 holds every change");
    assert_eq!(execution.stored().state, state.snapshot());
}

/// Proves repeated terminal selections share one result identity,
/// decided from memory, and one revision persists it.
///
/// # Panics
/// Panics when the identities differ or more than one revision is written.
#[tokio::test]
async fn duplicate_selections_share_one_result() {
    let execution = Admitted::new();
    let (state, _lease) = execution.claim();
    let outcome = ExecutedOutcome {
        verdict: VerificationVerdict::Passed,
        requirements: Vec::new(),
        steps: Vec::new(),
        evidence: BTreeMap::new(),
    };
    let started = chrono::Utc::now();
    let first = state
        .select(outcome.clone().into(), started)
        .expect("selected");
    let second = state.select(outcome.into(), started).expect("selected");
    assert_eq!(first, second, "both share one selected result");
    settled(&state).await.expect("the selection is accepted");
    assert_eq!(execution.history().appends.accepted().len(), 1);
}

/// Proves a recorded failure is the execution's one decision: a later
/// selection and a later failure both answer it and record nothing.
///
/// # Panics
/// Panics when a later decision supersedes the failure or is recorded.
#[tokio::test]
async fn a_recorded_failure_is_never_superseded() {
    let execution = Admitted::new();
    let (state, _lease) = execution.claim();
    let error = |code: &str| VerificationError {
        code: code.to_owned(),
        message: code.to_owned(),
    };
    let failed = state
        .fail(VerificationExecutionStatus::Errored, &error("engine"))
        .expect("the failure is recorded");
    assert!(matches!(failed, Decision::Failed(_)));
    let outcome = ExecutedOutcome {
        verdict: VerificationVerdict::Passed,
        requirements: Vec::new(),
        steps: Vec::new(),
        evidence: BTreeMap::new(),
    };
    let selected = state
        .select(outcome.into(), chrono::Utc::now())
        .expect("the decision reads");
    let refailed = state
        .fail(VerificationExecutionStatus::TimedOut, &error("later"))
        .expect("the decision reads");
    assert_eq!((&selected, &refailed), (&failed, &failed));
    assert!(state.snapshot().terminal.is_none());
    settled(&state).await.expect("the failure is accepted");
    assert_eq!(execution.history().appends.accepted().len(), 1);
}

/// Proves task input waits are the engine's latest snapshot: the same
/// snapshot stages no new revision, consumed evidence leaves every task
/// and drops a task left waiting for nothing, a terminal decision clears
/// them, and a writer that lost its lease changes nothing.
///
/// # Panics
/// Panics when a repeated snapshot stages a revision, consumption or a
/// decision leaves the wrong waits, or a stale writer records one.
#[tokio::test]
async fn input_waits_follow_the_snapshot_consumption_and_decision() {
    let wait = |name: &str, slots: &[&str]| InputWait {
        task_id: task(name),
        slots: slots
            .iter()
            .map(|slot| SlotName::new(*slot).expect("slot"))
            .collect(),
    };
    let execution = Admitted::new();
    let (state, _lease) = execution.claim();
    let written = || execution.history().appends.accepted().len();
    let snapshot = vec![wait("green", &["ci"]), wait("read-ci", &["ci", "later"])];
    state.waits(&snapshot).expect("recorded");
    settled(&state).await.expect("the snapshot is accepted");
    state.waits(&snapshot).expect("recorded again");
    settled(&state).await.expect("nothing new to accept");
    assert_eq!(written(), 1, "the same snapshot stages nothing");
    assert_eq!(state.snapshot().input_waits, snapshot);

    state
        .accept_evidence(&SlotName::new("ci").expect("slot"), EvidenceId::new_v7())
        .expect("accepted");
    assert_eq!(
        state.snapshot().input_waits,
        vec![wait("read-ci", &["later"])]
    );
    settled(&state).await.expect("the consumption is accepted");
    assert_eq!(written(), 2);

    let error = VerificationError {
        code: "cancelled".to_owned(),
        message: "cancelled".to_owned(),
    };
    state
        .fail(VerificationExecutionStatus::Cancelled, &error)
        .expect("decided");
    assert!(state.snapshot().input_waits.is_empty());

    let lost = CancellationToken::new();
    let (stale, _lease) = Admitted::new().claim_until(lost.clone());
    lost.cancel();
    assert!(stale.waits(&snapshot).is_err());
    assert!(stale.snapshot().input_waits.is_empty());
}

/// Proves a lost lease ends a queued writer's held revision, refuses every
/// later change, decision, and publication, and writes nothing more.
///
/// # Panics
/// Panics when the lost writer still records, writes, or reports persistence.
#[tokio::test]
async fn a_lost_lease_stops_a_queued_writer() {
    let lost = CancellationToken::new();
    let execution = Admitted::held();
    let (state, _lease) = execution.claim_until(lost.clone());
    state
        .begin(&Producer::plain(&task("factual-check"), 1))
        .expect("recorded in memory");
    arrived(&execution).await;
    lost.cancel();
    assert!(matches!(settled(&state).await, Err(StateError::Stale)));
    assert!(
        state
            .begin(&Producer::plain(&task("sensitive-check"), 1))
            .is_err()
    );
    let error = VerificationError {
        code: "engine".to_owned(),
        message: "engine".to_owned(),
    };
    assert!(matches!(
        state.fail(VerificationExecutionStatus::Errored, &error),
        Err(StateError::Stale)
    ));
    assert_eq!(
        publish(&state, ("draft", 1), "p1", "a", json!(1)),
        PublicationAcceptance::StaleLease
    );
    assert_eq!(state.snapshot().invocations.len(), 1);
    release(&execution, tokio::sync::Semaphore::MAX_PERMITS);
    tokio::task::yield_now().await;
    let appends = &execution.history().appends;
    assert_eq!(appends.offered().len(), 1, "nothing is written after loss");
    assert!(appends.accepted().is_empty());
}

/// Accept JSON `value` under `name` for provider call `call` of `task`'s
/// `attempt` into `state`.
///
/// # Panics
/// Panics when `name` is invalid or `value` does not serialize.
pub(crate) fn publish<W: HistoryRecording>(
    state: &RunState<W>,
    (task_id, attempt): (&str, u32),
    call: &str,
    name: &str,
    value: Value,
) -> PublicationAcceptance {
    let arguments = json!({ "name": name, "value": value });
    let publication = Publication {
        name: PublicationName::new(name).expect("name"),
        producer: Producer {
            step_id: task(task_id),
            item_index: None,
            iteration_index: None,
            attempt,
        },
        content: PublicationContent::Json { value },
    };
    state.accept_publication(
        PublicationCall {
            publication: &publication,
            call_id: call,
            arguments: &Sha256Hex::digest(
                &serde_json::to_vec(&arguments).expect("arguments serialize"),
            ),
            objects: &[],
            retained_bytes: 1,
        },
        PublicationBudget {
            max_count: 16,
            max_bytes: 1024,
        },
    )
}

/// The publication `report` of one Markdown File by `producer`, and the
/// descriptor the object store gave its bytes as `upload`. Every upload holds
/// the same bytes.
///
/// # Panics
/// Panics when the static name is invalid.
pub(crate) fn report(producer: Producer, upload: &str) -> (Publication, StoredObjectRef) {
    let bytes = b"# Kept\n";
    let size_bytes = bytes.len() as u64;
    let publication = Publication {
        name: PublicationName::new("report").expect("name"),
        producer,
        content: PublicationContent::File {
            manifest: PublicationManifest {
                files: vec![PublicationFile {
                    path: "report.md".to_owned(),
                    sha256: Sha256Hex::digest(bytes),
                    size_bytes,
                }],
                directories: Vec::new(),
            },
        },
    };
    let object = StoredObjectRef {
        storage_path: format!("tenant/evidence/sha256/kept/{upload}"),
        size_bytes,
        sha256: "digest-of-kept".to_owned(),
        content_type: Some("text/markdown".to_owned()),
        sse_marker: None,
        created_at: DateTime::UNIX_EPOCH,
    };
    (publication, object)
}

/// Proves one provider call keeps the one name and arguments it was
/// accepted with, live and in a state restored from its selected
/// history: its identical replay answers the
/// original receipt, the same call under another name or with another value
/// conflicts, another call cannot take the name, a fresh attempt may, and
/// nothing else is kept.
///
/// # Panics
/// Panics when a call acquires a second name or value, or a fresh
/// attempt cannot reuse the name.
#[tokio::test]
async fn a_call_keeps_its_original_publication() {
    let execution = Admitted::new();
    let (live, _lease) = execution.claim();
    let draft = ("draft", 1);
    assert_eq!(
        publish(&live, draft, "p1", "a", json!(1)),
        PublicationAcceptance::Accepted
    );
    assert_eq!(
        publish(&live, draft, "p1", "b", json!(1)),
        PublicationAcceptance::Conflict,
        "a live call cannot take a second name"
    );
    settled(&live).await.expect("the publication is selected");
    drop(live);
    execution.queue.expire();
    let (restored, _lease) = execution.claim();
    for (call, name, value, expected) in [
        (
            "p1",
            "a",
            1,
            PublicationAcceptance::Replayed(PublicationKind::Json),
        ),
        ("p1", "b", 1, PublicationAcceptance::Conflict),
        ("p1", "a", 2, PublicationAcceptance::Conflict),
        ("p2", "a", 1, PublicationAcceptance::Conflict),
    ] {
        assert_eq!(
            publish(&restored, draft, call, name, json!(value)),
            expected,
            "{call} {name} {value}"
        );
    }
    assert_eq!(
        publish(&restored, ("draft", 2), "p1", "a", json!(3)),
        PublicationAcceptance::Accepted,
        "a fresh attempt may reuse the name and call ID"
    );
    let kept: Vec<(u32, String, Value)> = restored
        .snapshot()
        .publications
        .into_iter()
        .map(|accepted| {
            let PublicationContent::Json { value } = accepted.publication.content else {
                panic!("only JSON was published");
            };
            (
                accepted.publication.producer.attempt,
                accepted.publication.name.as_str().to_owned(),
                value,
            )
        })
        .collect();
    assert_eq!(
        kept,
        [(1, "a".to_owned(), json!(1)), (2, "a".to_owned(), json!(3))]
    );
}

/// Proves a call accepted with one File keeps exactly that File, live and in
/// a state restored from its selected history:
/// another upload of the same bytes, equal in digest, length, and media type,
/// conflicts and changes no accepted descriptor or revision, while the
/// original descriptor and a lookup that proposes no File still answer the
/// original receipt.
///
/// # Panics
/// Panics when the substitute replays, the accepted publication or revision
/// changes, or the original call loses its receipt.
#[tokio::test]
async fn a_call_keeps_its_original_file() {
    let (original, substitute) = ("upload-a", "upload-b");
    let execution = Admitted::new();
    let (live, _lease) = execution.claim();
    assert_eq!(
        publish_report(&live, Producer::plain(&task("draft"), 1), original, 7, 1024),
        PublicationAcceptance::Accepted
    );
    settled(&live).await.expect("the publication is selected");
    let written = || execution.history().appends.offered().len();
    keeps_its_file("live", &live, (original, substitute), written).await;
    drop(live);
    execution.queue.expire();
    let (restored, _lease) = execution.claim();
    keeps_its_file("restored", &restored, (original, substitute), written).await;
}

/// A fresh claim holds the publications the last one accepted, in their order
/// and each with its own producer, exact File and charge, and lets the
/// execution retain only what they left of its byte budget.
///
/// # Panics
/// Panics when a receipt differs from the live one, or the restored charges
/// allow more or less than the remaining bytes.
#[tokio::test]
async fn a_restored_execution_keeps_its_receipts_and_their_charges() {
    const MAX_BYTES: u64 = 200;
    let item = |item| Producer {
        item_index: Some(item),
        ..Producer::plain(&task("each"), 1)
    };
    let accepted = [
        (item(1), "upload-a", 100),
        (item(0), "upload-b", 20),
        (Producer::plain(&task("draft"), 2), "upload-c", 3),
    ];
    let admitted = Admitted::new();
    let (live, _lease) = admitted.claim();
    for (producer, upload, charge) in accepted.clone() {
        let answer = publish_report(&live, producer, upload, charge, MAX_BYTES);
        assert_eq!(answer, PublicationAcceptance::Accepted, "{upload}");
    }
    settled(&live).await.expect("the receipts are selected");
    let original = live.snapshot().publications;
    drop(live);
    admitted.queue.expire();

    let (restored, _lease) = admitted.claim();
    let kept = restored.snapshot().publications;
    assert_eq!(kept, original);
    assert_eq!(kept.len(), accepted.len());
    assert!(kept.is_sorted_by(|one, next| one.sequence < next.sequence));
    for (kept, (producer, upload, charge)) in kept.iter().zip(accepted.clone()) {
        let (publication, object) = report(producer, upload);
        assert_eq!(kept.publication, publication, "{upload}");
        assert_eq!(kept.objects, [object], "{upload}");
        assert_eq!(kept.retained_bytes, charge, "{upload}");
    }
    let next = || Producer::plain(&task("next"), 1);
    let offer = |charge| publish_report(&restored, next(), "upload-d", charge, MAX_BYTES);
    let over = PublicationAcceptance::OverBudget(PublicationLimit::Bytes);
    assert_eq!(offer(78), over, "77 bytes are left");
    for (producer, upload, charge) in accepted {
        assert_eq!(
            publish_report(&restored, producer, upload, charge, MAX_BYTES),
            PublicationAcceptance::Replayed(PublicationKind::File),
            "{upload}: a replay charges nothing"
        );
    }
    assert_eq!(offer(77), PublicationAcceptance::Accepted);
}

/// Accept the [`report`] stored as `upload` for call `file` of `producer` into
/// `state`, retaining `charge` of at most `max_bytes`.
pub(crate) fn publish_report<W: HistoryRecording>(
    state: &RunState<W>,
    producer: Producer,
    upload: &str,
    charge: u64,
    max_bytes: u64,
) -> PublicationAcceptance {
    let (publication, object) = report(producer, upload);
    state.accept_publication(
        PublicationCall {
            publication: &publication,
            call_id: "file",
            arguments: &Sha256Hex::digest(b"report"),
            retained_bytes: charge,
            objects: &[object],
        },
        PublicationBudget {
            max_count: 16,
            max_bytes,
        },
    )
}

/// Assert `state`, holding only the [`report`] stored as `original`, answers
/// its receipt to that File and to a lookup, refuses the same bytes stored as
/// `substitute`, and changes nothing, `written` counting its revisions.
///
/// # Panics
/// As [`a_call_keeps_its_original_file`].
async fn keeps_its_file<W: HistoryRecording>(
    label: &str,
    state: &RunState<W>,
    (original, substitute): (&str, &str),
    written: impl Fn() -> usize,
) {
    let replayed = PublicationAcceptance::Replayed(PublicationKind::File);
    let (publication, object) = report(Producer::plain(&task("draft"), 1), original);
    let kept = state.snapshot().publications;
    let revisions = written();
    assert_eq!(kept.len(), 1, "{label}");
    assert_eq!(kept[0].publication, publication, "{label}");
    assert_eq!(kept[0].objects, [object], "{label}");
    assert_eq!(
        publish_report(
            state,
            Producer::plain(&task("draft"), 1),
            substitute,
            7,
            1024
        ),
        PublicationAcceptance::Conflict,
        "{label}: a same-digest substitute is another File"
    );
    assert_eq!(
        publish_report(state, Producer::plain(&task("draft"), 1), original, 7, 1024),
        replayed,
        "{label}: the original File replays"
    );
    let lookup = PublicationCall {
        publication: &publication,
        call_id: "file",
        arguments: &Sha256Hex::digest(b"report"),
        objects: &[],
        retained_bytes: 0,
    };
    assert_eq!(
        state.publication_receipt(lookup),
        Some(replayed),
        "{label}: a lookup proposes no File"
    );
    settled(state).await.expect("nothing is pending");
    assert_eq!(state.snapshot().publications, kept, "{label}");
    assert_eq!(written(), revisions, "{label}: a revision was written");
}

/// Recording hosted Agent session turns updates the live state, prunes
/// superseded turns on compaction checkpoints, persists through the
/// background flusher, and refuses writes once the writer's lease is lost.
///
/// # Panics
/// Panics when turns are not recorded, pruned, persisted, or fenced after
/// lease loss.
#[tokio::test]
async fn agent_session_turns_persist_prune_and_fence_on_lease_loss() {
    let lost = CancellationToken::new();
    let (state, _lease) = Admitted::new().claim_until(lost.clone());
    let session_id = "tenant:exec:step:inspect:-:-";

    state
        .record(session_id, json!({ "role": "user", "content": "turn 1" }))
        .expect("turn 1 records");
    state
        .record(
            session_id,
            json!({
                "role": "assistant",
                "content": "compacted",
                "compaction": { "method": "summary" }
            }),
        )
        .expect("checkpoint records");
    state
        .record(
            session_id,
            json!({ "role": "assistant", "content": "after" }),
        )
        .expect("post-checkpoint turn records");

    let turns = state.agent_session_turns(session_id, 10);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["content"], "compacted");
    assert_eq!(turns[1]["content"], "after");
    let trailing = state.agent_session_turns(session_id, 1);
    assert_eq!(trailing.len(), 1);
    assert_eq!(trailing[0]["content"], "after");
    assert!(state.agent_session_turns(session_id, 0).is_empty());

    settled(&state)
        .await
        .expect("compacted session revision persists");

    lost.cancel();
    let err = state
        .record(
            session_id,
            json!({ "role": "assistant", "content": "stale-write" }),
        )
        .expect_err("lease-lost writer must refuse session turn writes");
    assert_eq!(err, StateError::Stale.to_string());
    assert_eq!(
        state.agent_session_turns(session_id, 10).len(),
        2,
        "refused stale write must not mutate live state"
    );
}
