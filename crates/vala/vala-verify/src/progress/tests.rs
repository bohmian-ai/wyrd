//! One claim's incremental writer against storage and a queue that lose
//! replies, hold writes and change owner.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::DateTime;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use vala_verify_agent::SessionState as _;
use vala_verify_eval::{
    BlockClock, Checkpoints as _, DriftChecks, EffectBound, EngineError, Growth,
};
use vala_verify_history::{
    Admission, Candidate, Extent, FRAME_BYTES, Frame, History, HistoryKey, Pointer,
};
use wyrd_spec::DataTenantId;
use wyrd_spec::ids::{EvidenceId, ExecutionId, SlotName};
use wyrd_spec::verification::execution::{
    ExecutedOutcome, InputWait, InvocationSettlement, Producer, Speculation,
};
use wyrd_spec::verification::state::{
    ApprovalOccurrence, ControlRecord, ExecutionIdentity, ExecutionState,
};
use wyrd_spec::verification::{
    TaskId, VerificationError, VerificationExecutionStatus, VerificationVerdict,
};

use super::{HistoryQueue, SelectedProgress, Selection};
use crate::dispatch::Dispatcher;
use crate::dispatch::tests::MemoryScope;
use crate::engine::tests::{
    Delivery, LEASE, MemoryHistory, MemoryLease, MemoryQueue, MemoryRecording, reference,
};
use crate::state::tests::{publish, publish_report, succeeded};
use crate::{PublicationAcceptance, RunState, StateError, VerificationQueue as _};

/// A claim's live state here.
pub(crate) type Live = RunState<MemoryRecording>;

/// One admitted execution, its storage and its queue.
pub(crate) struct Admitted {
    /// The execution.
    pub(crate) key: HistoryKey,
    /// The exact Cards it was admitted for.
    pub(crate) identity: ExecutionIdentity,
    /// Its storage.
    pub(crate) recording: MemoryRecording,
    /// Its queue.
    pub(crate) queue: MemoryQueue,
}

impl Admitted {
    /// A new runnable execution with its input selected, over storage that
    /// answers every write.
    ///
    /// # Panics
    /// Panics when the static input cannot be offered.
    pub(crate) fn new() -> Self {
        let recording = MemoryRecording::default();
        let release = &recording.history.appends.release;
        release.add_permits(Semaphore::MAX_PERMITS);
        Self::beside(recording, MemoryQueue::default())
    }

    /// As [`Self::new`], over storage that holds every write until a test
    /// releases it.
    ///
    /// # Panics
    /// As [`Self::new`].
    pub(crate) fn held() -> Self {
        Self::beside(MemoryRecording::default(), MemoryQueue::default())
    }

    /// As [`Self::new`], over the shared `recording` and `queue`.
    ///
    /// # Panics
    /// As [`Self::new`].
    fn beside(recording: MemoryRecording, queue: MemoryQueue) -> Self {
        let key = HistoryKey {
            tenant: DataTenantId::new_v7(),
            execution: ExecutionId::new_v7(),
            admission_at: DateTime::UNIX_EPOCH,
        };
        let identity = ExecutionIdentity {
            verifier: reference("Verifier"),
            subject: reference("Service"),
            deployment_environment: None,
            group_id: None,
            owner_card_uid: None,
        };
        let input = Admission {
            identity: identity.clone(),
            inputs: BTreeMap::new(),
            routes: BTreeMap::new(),
            source: None,
        };
        let input = Candidate::input(key, &input, &recording.history.ledger).expect("it fits");
        let frames = input.frames().map(Frame::into_owned);
        recording
            .history
            .frames
            .lock()
            .expect("frames")
            .extend(frames);
        let slot = queue.reserve().expect("a free slot");
        MemoryQueue::activate(slot, key, input.pointer(), "progress");
        Self {
            key,
            identity,
            recording,
            queue,
        }
    }

    /// The pair the row holds.
    pub(crate) fn selected(&self) -> Pointer {
        self.queue.selected(self.key)
    }

    /// The execution's stored history.
    pub(crate) fn history(&self) -> &MemoryHistory {
        &self.recording.history
    }

    /// The progress a claim under `lease` finds selected and advances.
    ///
    /// # Panics
    /// Panics when the row selects nothing.
    pub(crate) fn progress(&self, lease: &MemoryLease) -> SelectedProgress<MemoryRecording> {
        let recording = self.recording.clone();
        SelectedProgress::new(recording, (), lease.clone(), self.key, self.selected())
    }

    /// Claim the execution and resume what its row selects.
    ///
    /// # Panics
    /// Panics when it is not runnable or its history cannot be read.
    pub(crate) fn claim(&self) -> (Live, MemoryLease) {
        self.claim_until(CancellationToken::new())
    }

    /// As [`Self::claim`], until the lease is `lost`.
    ///
    /// # Panics
    /// As [`Self::claim`].
    pub(crate) fn claim_until(&self, lost: CancellationToken) -> (Live, MemoryLease) {
        let lease = self.queue.claim();
        let deadline = Instant::now() + Duration::from_mins(1);
        let state = RunState::resume(self.progress(&lease), self.stored(), deadline, lost);
        (state, lease)
    }

    /// The selected history, read back through the shared decoder.
    ///
    /// # Panics
    /// Panics when it cannot be read.
    pub(crate) fn stored(&self) -> History {
        let history = self.history().inspect(self.key, self.selected());
        history.expect("the selected history reads")
    }

    /// Assert the row selects exactly what `state` holds, read back through
    /// the shared decoder.
    ///
    /// # Panics
    /// Panics when it does not.
    fn assert_holds(&self, state: &Live, case: &str) {
        assert_eq!(self.stored().state, state.snapshot(), "{case}");
    }
}

/// The first attempt of `step`.
///
/// # Panics
/// Panics when `step` is not a task ID.
fn attempt(step: &str) -> Producer {
    Producer::plain(&TaskId::new(step).expect("task id"), 1)
}

/// Record a turn of three frames in `state`.
///
/// # Panics
/// Panics when the writer stopped.
fn record_large(state: &Live) {
    let turn = json!({ "text": "x".repeat(2 * FRAME_BYTES) });
    state.record("session", turn).expect("the turn is recorded");
}

/// Wait for `state`'s outcome of [`RunState::persisted`].
///
/// # Errors
/// Returns the outcome's own [`StateError`].
///
/// # Panics
/// Panics when it does not settle within half a minute.
async fn persisted(state: &Live) -> Result<(), StateError> {
    tokio::time::timeout(Duration::from_secs(30), state.persisted())
        .await
        .expect("persistence settles")
}

/// Let every task run until nothing is ready, spending no more than a
/// second.
async fn quiet() {
    tokio::time::sleep(Duration::from_secs(1)).await;
}

/// A lost append reply and a lost selection, whichever way it was lost, end
/// in one logical advance: the append repeats the identical frames under the
/// identical identities, a selection that applied is only confirmed, one that
/// did not is sent again, and a failed observation decides nothing.
///
/// # Panics
/// Panics when bytes or identities change between tries, a pair is selected
/// twice, or the progress is not the live state.
#[tokio::test(start_paused = true)]
async fn a_lost_reply_is_reconciled_into_one_advance() {
    for (case, appends, deliveries, unobservable) in [
        ("nothing lost", 1, vec![], 0),
        ("append replies", 3, vec![], 1),
        ("a selection's reply", 1, vec![Delivery::LostReply], 1),
        (
            "a selection",
            1,
            vec![Delivery::LostRequest, Delivery::LostRequest],
            0,
        ),
        (
            "both",
            2,
            vec![Delivery::LostRequest, Delivery::LostReply],
            2,
        ),
    ] {
        let admitted = Admitted::new();
        let input = admitted.selected();
        let (state, lease) = admitted.claim();
        let history = admitted.history();
        history.lost_replies.store(appends - 1, Ordering::SeqCst);
        admitted.queue.deliver_next(deliveries);
        admitted.queue.unobservable(unobservable);
        record_large(&state);
        persisted(&state).await.expect(case);

        let offered = history.appends.offered();
        assert_eq!(offered.len(), appends, "{case}");
        assert_eq!(offered[0].len(), 3, "{case}");
        let ids = |frames: &[Frame<'_>]| frames.iter().map(Frame::id).collect::<Vec<_>>();
        for retry in &offered {
            assert_eq!(retry, &offered[0], "{case}: a retry changed its bytes");
            assert_eq!(ids(retry), ids(&offered[0]), "{case}");
        }
        assert!(admitted.queue.delivered(), "{case}");
        let advances = admitted.queue.advances();
        assert_eq!(advances.len(), 1, "{case}: {advances:?}");
        assert_eq!(advances[0].previous(), input, "{case}");
        assert_eq!(advances[0].next().revision, 1, "{case}");
        assert_eq!(advances[0].next(), offered[0][0].header.pointer, "{case}");
        admitted.assert_holds(&state, case);

        let token = lease.token();
        for frame in history.frames.lock().expect("frames").iter() {
            let text = String::from_utf8_lossy(&frame.bytes);
            assert!(!text.contains(&token.to_string()), "{case}: a lease secret");
            let bytes = token.as_bytes();
            assert!(!frame.bytes.windows(16).any(|part| part == bytes), "{case}");
        }
    }
}

/// Nothing is selected while a frame is unacknowledged, and nothing counts as
/// persisted, so no claim ends on it, while its batch is only acknowledged.
///
/// # Panics
/// Panics when a batch is selected or reported before either.
#[tokio::test(start_paused = true)]
async fn acknowledgement_alone_is_not_progress() {
    let admitted = Admitted::new();
    let (state, _lease) = admitted.claim();
    admitted
        .history()
        .lost_replies
        .store(usize::MAX, Ordering::SeqCst);
    admitted.queue.deliver_next([Delivery::Stalls]);
    record_large(&state);
    quiet().await;
    assert!(
        !admitted.queue.delivered(),
        "selected before its last frame"
    );
    admitted.history().lost_replies.store(0, Ordering::SeqCst);
    until_delivered(&admitted.queue).await;
    assert_eq!(
        admitted.history().appends.accepted().last().map(Vec::len),
        Some(3)
    );
    let waiting = tokio::time::timeout(Duration::from_secs(5), state.persisted());
    waiting
        .await
        .expect_err("an unselected batch is not progress");
    assert_eq!(admitted.queue.advances(), []);
}

/// Wait until `queue` used every arranged delivery.
///
/// # Panics
/// Panics when it does not within a minute.
async fn until_delivered(queue: &MemoryQueue) {
    tokio::time::timeout(Duration::from_mins(1), async {
        while !queue.delivered() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the selection is sent");
}

/// Whichever order a selection and a takeover commit in, the row advances
/// once and only the new owner continues from it: the former owner stops,
/// even when it observes its own successor, never appends again, and its
/// unselected batch is nobody's predecessor. A selection that arrives after
/// the takeover is refused although the row still holds its predecessor. An
/// execution beside it progresses throughout.
///
/// # Panics
/// Panics when a former owner continues, a pair is selected twice, a loser is
/// followed, or the peer waits.
#[tokio::test(start_paused = true)]
async fn a_takeover_inherits_or_fences_the_advance() {
    for (case, delivery, inherited) in [
        ("selected, then taken over", Some(Delivery::LostReply), true),
        (
            "taken over, then delivered",
            Some(Delivery::Delayed(LEASE / 2)),
            false,
        ),
        ("taken over before the append was known", None, false),
    ] {
        let admitted = Admitted::new();
        let (former, _lease) = admitted.claim();
        let peer = Admitted::beside(admitted.recording.clone(), admitted.queue.clone());
        let (beside, _peer_lease) = peer.claim();
        let input = admitted.selected();
        if delivery.is_none() {
            admitted.history().lost_replies.store(1, Ordering::SeqCst);
        }
        // The former owner cannot look at the row before it is taken over.
        admitted.queue.unobservable(1);
        admitted.queue.deliver_next(delivery);
        former.begin(&attempt("former")).expect("it begins");
        until_delivered(&admitted.queue).await;
        while admitted.history().appends.accepted().is_empty() {
            tokio::task::yield_now().await;
        }
        let offered = admitted.history().appends.offered().len();
        admitted.queue.expire_one(admitted.key);
        let (next, _held) = admitted.claim();
        beside.begin(&attempt("peer")).expect("the peer begins");
        persisted(&beside).await.expect("the peer is not blocked");
        peer.assert_holds(&beside, case);

        let stopped = persisted(&former).await;
        assert!(matches!(stopped, Err(StateError::Stale)), "{case}");
        let arrived: Vec<_> = admitted
            .queue
            .refused()
            .iter()
            .map(Selection::previous)
            .collect();
        if matches!(delivery, Some(Delivery::Delayed(_))) {
            assert_eq!(arrived, [input], "{case}: the queue never decided");
        } else {
            assert_eq!(arrived, [], "{case}");
        }
        if !inherited {
            assert_eq!(admitted.selected(), input, "{case}: the pair moved");
        }
        former
            .begin(&attempt("late"))
            .expect_err("a former owner changes nothing");
        quiet().await;
        let own = |frames: &Vec<Frame<'_>>| frames[0].header.key == admitted.key;
        let offers = admitted.history().appends.offered();
        assert_eq!(
            offers.iter().filter(|frames| own(frames)).count(),
            offered,
            "{case}"
        );
        let loser = offers.iter().find(|frames| own(frames)).expect("an append")[0]
            .header
            .pointer;

        assert_eq!(
            next.snapshot().invocations.len(),
            usize::from(inherited),
            "{case}"
        );
        next.begin(&attempt("next")).expect("it begins");
        persisted(&next).await.expect("the new owner continues");
        admitted.assert_holds(&next, case);
        let advances = admitted.queue.advances();
        let own: Vec<_> = advances
            .iter()
            .filter(|advance| advance.key() == admitted.key)
            .collect();
        assert_eq!(own.len(), 1 + usize::from(inherited), "{case}");
        assert_eq!(own[0].previous(), input, "{case}");
        if inherited {
            assert_eq!((own[0].next(), own[1].previous()), (loser, loser), "{case}");
        } else {
            assert_ne!(own[0].next(), loser, "{case}: a loser was selected");
            let frames = admitted.history().frames.lock().expect("frames");
            let kept = frames.iter().any(|frame| frame.header.pointer == loser);
            assert!(kept, "{case}: the loser is still stored");
        }
    }
}

/// A selection that arrives once its lease expired is refused although nobody
/// took the execution over and the row still holds its predecessor. An
/// execution beside it progresses meanwhile, and the next claim continues
/// from that predecessor, never from the refused batch.
///
/// # Panics
/// Panics when the expired lease selects, its owner continues, the peer
/// waits, or the refused batch is followed.
#[tokio::test(start_paused = true)]
async fn an_expired_unreclaimed_lease_cannot_select() {
    let admitted = Admitted::new();
    let (expired, _lease) = admitted.claim();
    let peer = Admitted::beside(admitted.recording.clone(), admitted.queue.clone());
    let (beside, _peer_lease) = peer.claim();
    let input = admitted.selected();
    admitted.queue.deliver_next([Delivery::Delayed(LEASE)]);
    expired.begin(&attempt("expired")).expect("it begins");
    until_delivered(&admitted.queue).await;
    beside.begin(&attempt("peer")).expect("the peer begins");
    persisted(&beside).await.expect("the peer is not blocked");
    peer.assert_holds(&beside, "beside a selection on its way");

    let stopped = persisted(&expired).await;
    assert!(matches!(stopped, Err(StateError::Stale)));
    let refused = admitted.queue.refused();
    let [late] = refused[..] else {
        panic!("one late selection: {refused:?}");
    };
    assert_eq!((late.key(), late.previous()), (admitted.key, input));
    assert_eq!(admitted.selected(), input, "the pair moved");

    let (next, _held) = admitted.claim();
    assert_eq!(next.snapshot().invocations, [], "a loser was followed");
    next.begin(&attempt("next")).expect("it begins");
    persisted(&next).await.expect("the next claim continues");
    admitted.assert_holds(&next, "the next claim");
    let advances = admitted.queue.advances();
    let own: Vec<_> = advances
        .iter()
        .filter(|advance| advance.key() == admitted.key)
        .collect();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].previous(), input);
    assert_ne!(own[0].next(), late.next(), "a loser was selected");
}

/// A row that diverged under an owned lease, a row that is gone and a batch
/// storage refuses each stop the writer without another try.
///
/// # Panics
/// Panics when the writer continues or selects anything.
#[tokio::test(start_paused = true)]
async fn divergence_and_refusal_stop_the_writer() {
    for case in ["diverged", "gone", "refused"] {
        let admitted = Admitted::new();
        let (state, _lease) = admitted.claim();
        match case {
            "refused" => admitted
                .history()
                .appends
                .refuse
                .store(true, Ordering::SeqCst),
            "gone" => admitted.queue.remove(admitted.key),
            _ => admitted.queue.replace_selected(
                admitted.key,
                Pointer {
                    revision: 1,
                    digest: wyrd_spec::auth::Sha256Hex::digest(b"other"),
                },
            ),
        }
        state.begin(&attempt("review")).expect("it begins");
        let stopped = persisted(&state).await;
        assert!(matches!(stopped, Err(StateError::Stale)), "{case}");
        quiet().await;
        assert_eq!(admitted.history().appends.offered().len(), 1, "{case}");
        assert_eq!(admitted.queue.advances(), [], "{case}");
    }
}

/// One change a claim makes to its state, and what it is called.
type Change = (&'static str, Box<dyn Fn(&Live)>);

/// The occurrence of the approval step for `item`.
///
/// # Panics
/// Panics when the static step name is invalid.
fn occurrence(item: Option<u32>) -> ApprovalOccurrence {
    ApprovalOccurrence {
        step: TaskId::new("sign-off").expect("task id"),
        item,
        iteration: None,
        message: "Ship?".to_owned(),
    }
}

/// Every kind of change a claim records before it decides, in an order one
/// execution could make them.
///
/// # Panics
/// Panics when a static name is invalid; a change panics when it is refused.
fn changes() -> Vec<Change> {
    let slot = |name: &str| SlotName::new(name).expect("slot");
    let evidence = EvidenceId::new_v7();
    let turn = |turn: Value| -> Box<dyn Fn(&Live)> {
        Box::new(move |state| state.record("session", turn.clone()).expect("a turn"))
    };
    let begin = || -> Box<dyn Fn(&Live)> {
        Box::new(|state| state.begin(&attempt("draft")).expect("it begins"))
    };
    vec![
        ("begin", begin()),
        ("spend", Box::new(|state| state.spent(&attempt("draft"), 2))),
        (
            "release",
            Box::new(|state| state.forget(&attempt("draft"), 3).expect("released")),
        ),
        ("begin the released attempt again", begin()),
        (
            "publish",
            Box::new(|state| {
                let accepted = publish(state, ("draft", 1), "p1", "a", json!({ "z": 1, "a": 0.1 }));
                assert_eq!(accepted, PublicationAcceptance::Accepted);
            }),
        ),
        (
            "publish a File",
            Box::new(|state| {
                let accepted = publish_report(state, attempt("draft"), "upload-a", 40, 1024);
                assert_eq!(accepted, PublicationAcceptance::Accepted);
            }),
        ),
        (
            "give back an attempt that published",
            Box::new(|state| state.forget(&attempt("draft"), 4).expect("kept")),
        ),
        (
            "settle",
            Box::new(move |state| {
                let mut settled = succeeded("draft", 1);
                if let InvocationSettlement::Action { sources, .. } = &mut settled {
                    sources.extend(["answer", "logs"].map(slot));
                }
                let settled = state.settle(&attempt("draft"), settled.into());
                settled.expect("settled");
            }),
        ),
        (
            "control",
            Box::new(|state| {
                let frozen = ControlRecord::Items {
                    step: TaskId::new("each").expect("task id"),
                    items: vec![json!({ "b": 1, "a": 2 }), json!(null)],
                };
                state.control(&frozen).expect("frozen");
            }),
        ),
        (
            "discard a speculative step",
            Box::new(|state| {
                let discarded = ControlRecord::Disposition {
                    step: TaskId::new("early").expect("task id"),
                    speculation: Speculation::Discarded,
                    reason: "when `steps.guard.output` was false".to_owned(),
                };
                state.control(&discarded).expect("discarded");
            }),
        ),
        (
            "reach an approval",
            Box::new(move |state| state.reached(&occurrence(None)).expect("reached")),
        ),
        (
            "hold tasks for inputs",
            Box::new(move |state| {
                let waits = [("green", vec!["ci"]), ("later", vec!["ci", "logs"])];
                let waits = waits.map(|(name, slots)| InputWait {
                    task_id: TaskId::new(name).expect("task id"),
                    slots: slots.into_iter().map(slot).collect(),
                });
                state.waits(&waits).expect("held");
            }),
        ),
        (
            "park",
            Box::new(move |state| {
                let waiting = [slot("ci"), slot("logs")].into();
                let approvals = vec![occurrence(None), occurrence(Some(0))];
                state.wait(waiting, approvals).expect("parked");
            }),
        ),
        (
            "supply evidence",
            Box::new(move |state| {
                state.accept_evidence(&slot("ci"), evidence).expect("taken");
            }),
        ),
        ("turn", turn(json!({ "role": "user", "content": "one" }))),
        (
            "compact",
            turn(json!({ "role": "assistant", "compaction": { "method": "summary" } })),
        ),
        ("turn after", turn(json!({ "role": "user", "at": 2 }))),
    ]
}

/// A history that parks ends in its wait however it got there: with the
/// approval already reached, and again after a resumed claim worked on. A
/// claim that only rechecks the wait records nothing, however often.
///
/// # Panics
/// Panics when a parked history ends otherwise or a recheck is recorded.
#[tokio::test(start_paused = true)]
async fn a_parked_history_ends_in_its_wait() {
    let admitted = Admitted::new();
    let park = |state: &Live| {
        let waited = state.wait(BTreeSet::new(), vec![occurrence(None)]);
        waited.expect("parked");
    };
    let mut advances = 0;
    for (case, works, parks) in [
        ("reached", true, true),
        ("rechecked", false, true),
        ("rechecked again", false, true),
        ("released", true, false),
        ("parked again", false, true),
    ] {
        let (state, _lease) = admitted.claim();
        if works {
            state.reached(&occurrence(None)).expect("reached");
            let turn = json!({ "role": "user", "content": case });
            state.record("session", turn).expect("recorded");
            advances += 1;
        }
        if parks {
            let parked = admitted.stored().parked;
            park(&state);
            advances += usize::from(!works && !parked);
        }
        persisted(&state).await.expect(case);
        assert_eq!(admitted.stored().parked, parks, "{case}");
        assert_eq!(admitted.queue.advances().len(), advances, "{case}");
        admitted.queue.expire();
    }
}

/// Every kind of change a claim can make reads back as the live state it
/// made, whether each is selected alone or all are selected together, and
/// under either terminal decision. A released attempt keeps both of its
/// occurrences.
///
/// # Panics
/// Panics when a change is not captured, is captured unlike it was applied,
/// or depends on where batches end.
#[tokio::test(start_paused = true)]
async fn every_change_reads_back_as_the_live_state() {
    for (apart, passes) in [(true, true), (true, false), (false, true), (false, false)] {
        let admitted = Admitted::new();
        let (state, _lease) = admitted.claim();
        let changes = changes();
        for (case, change) in &changes {
            let before = state.snapshot();
            change(&state);
            assert_ne!(state.snapshot(), before, "{case} changes nothing");
            if apart {
                persisted(&state).await.expect(case);
                admitted.assert_holds(&state, case);
            }
        }
        let held = state.snapshot();
        let draft = |(sequence, spent, released)| (sequence, attempt("draft"), spent, released);
        let drafts: Vec<_> = held
            .invocations
            .iter()
            .map(|record| {
                let spend = (record.tool_calls_spent, record.released);
                (record.sequence, record.producer.clone(), spend.0, spend.1)
            })
            .collect();
        assert_eq!(drafts, [(1, 3, true), (2, 4, false)].map(draft));
        if passes {
            let outcome = ExecutedOutcome {
                verdict: VerificationVerdict::Passed,
                requirements: Vec::new(),
                steps: Vec::new(),
                evidence: BTreeMap::new(),
            };
            state
                .select(outcome.into(), chrono::DateTime::UNIX_EPOCH)
                .expect("decided");
        } else {
            let error = VerificationError {
                code: "engine".to_owned(),
                message: "engine".to_owned(),
            };
            state
                .fail(VerificationExecutionStatus::Errored, &error)
                .expect("decided");
        }
        persisted(&state).await.expect("the decision is selected");
        admitted.assert_holds(&state, "decided");
        let selections = if apart { changes.len() + 1 } else { 1 };
        assert_eq!(admitted.queue.advances().len(), selections);
    }
}

/// Wherever one claim ends and the next begins, the next holds exactly what
/// the last one did and makes the rest of the changes to the same state: a
/// released attempt is begun again under the same number and never twice, no
/// ended wait returns, no turn repeats and nothing is renumbered.
///
/// # Panics
/// Panics when a fresh claim holds anything else, or continues otherwise.
#[tokio::test(start_paused = true)]
async fn a_fresh_claim_makes_every_later_change_the_same() {
    let admitted = Admitted::new();
    let changes = changes();
    let mut held = Vec::new();
    // What each prefix of the changes leaves in one uninterrupted claim.
    let (whole, _lease) = admitted.claim();
    held.push(whole.snapshot());
    for (_, change) in &changes {
        change(&whole);
        held.push(whole.snapshot());
    }
    // A state apart from the identities each execution gets anew.
    let known = |mut state: ExecutionState| {
        state.identity = None;
        for approval in &mut state.approvals {
            approval.approval_id = held[held.len() - 1].approvals[0].approval_id;
        }
        state
    };
    for cut in 0..=changes.len() {
        let case = changes.get(cut).map_or("the end", |(case, _)| case);
        let admitted = Admitted::new();
        let (first, _lease) = admitted.claim();
        changes[..cut].iter().for_each(|(_, change)| change(&first));
        persisted(&first).await.expect(case);
        let left = first.snapshot();
        drop(first);
        admitted.queue.expire();
        let (next, _lease) = admitted.claim();
        assert_eq!(next.snapshot(), left, "restored before {case}");
        assert_eq!(known(left), known(held[cut].clone()), "before {case}");
        changes[cut..].iter().for_each(|(_, change)| change(&next));
        persisted(&next).await.expect(case);
        admitted.assert_holds(&next, case);
        let whole = held[changes.len()].clone();
        assert_eq!(known(next.snapshot()), known(whole), "resumed at {case}");
    }
}

/// While one batch is held, live work goes on, nothing else is written, and
/// everything it did becomes the one next batch. Selected bytes grow only by
/// what is new: a large early value is stored once however many small updates
/// follow, whether they flush apart or together.
///
/// # Panics
/// Panics when live work waits, two batches are outstanding, or an old value
/// is stored again.
#[tokio::test(start_paused = true)]
async fn a_held_batch_coalesces_and_never_repeats_old_facts() {
    let admitted = Admitted::new();
    let (state, _lease) = admitted.claim();
    let (appends, input) = (&admitted.history().appends, admitted.selected());
    appends.release.forget_permits(Semaphore::MAX_PERMITS);
    record_large(&state);
    quiet().await;
    for at in 0..20 {
        let step = attempt(&format!("step-{at}"));
        state.begin(&step).expect("independent work continues");
        state.spent(&step, 1);
    }
    quiet().await;
    assert_eq!(state.snapshot().invocations.len(), 20);
    assert_eq!(appends.offered().len(), 1, "one batch is outstanding");
    appends.release.add_permits(Semaphore::MAX_PERMITS);
    persisted(&state).await.expect("both batches are selected");
    assert_eq!(appends.offered().len(), 2, "the held changes coalesced");
    for at in 20..40 {
        state
            .begin(&attempt(&format!("step-{at}")))
            .expect("it begins");
        persisted(&state).await.expect("it is selected alone");
    }
    admitted.assert_holds(&state, "coalesced and apart");

    let advances = admitted.queue.advances();
    assert_eq!(advances.len(), 22);
    assert_eq!(advances[0].previous(), input);
    let sizes: Vec<_> = appends
        .accepted()
        .iter()
        .map(|frames| frames.iter().map(|frame| frame.bytes.len()).sum::<usize>())
        .collect();
    assert!(sizes[0] > 2 * FRAME_BYTES);
    assert!(sizes[1] < 20 * 512, "{sizes:?}");
    assert!(sizes[2..].iter().all(|size| *size < 256), "{sizes:?}");
    // The large value is in the live state and with the run that made it, and
    // in no batch.
    let held = admitted.history().ledger.used();
    let large = 2 * FRAME_BYTES as u64;
    assert!((2 * large..3 * large).contains(&held), "{held}");
}

/// While one admitted attempt may fill the history, another waits: it goes on
/// once the first gives its room back, and ends with the writer, still
/// unadmitted, when the execution is taken over. Every byte charged for
/// either is returned with the claim.
///
/// # Panics
/// Panics when both are admitted, a waiter is never woken, a former owner
/// admits anything, or memory is kept.
#[tokio::test(start_paused = true)]
async fn a_waiting_attempt_goes_on_or_ends_with_its_writer() {
    let admitted = Admitted::new();
    let (state, lease) = admitted.claim();
    let attempts = [attempt("first"), attempt("second"), attempt("third")];
    let admit = |at: usize| {
        state.admit(Growth::Effect {
            producer: &attempts[at],
            settlement: succeeded("any", 1),
            bound: Some(EffectBound::returning(Extent::LIMIT.bytes / 3)),
        })
    };
    let waits = Duration::from_secs(5);
    let first = admit(0).await.expect("it fits alone");
    let mut second = Box::pin(admit(1));
    let waiting = tokio::time::timeout(waits, &mut second).await;
    assert!(waiting.is_err(), "two attempts share one room");
    drop(first);
    let held = second.await.expect("the first's room is free");

    let mut third = Box::pin(admit(2));
    let waiting = tokio::time::timeout(waits, &mut third).await;
    assert!(waiting.is_err(), "two attempts share one room");
    admitted.queue.expire();
    let (next, _held) = admitted.claim();
    state.begin(&attempts[1]).expect("it does not know yet");
    let refused = tokio::time::timeout(waits, third).await;
    let refused = refused.expect("the writer's end wakes it");
    assert!(matches!(refused, Err(EngineError::Checkpoint(_))));
    assert!(matches!(admit(0).await, Err(EngineError::Checkpoint(_))));
    assert_eq!(
        next.snapshot().invocations,
        [],
        "a former owner recorded it"
    );
    drop((held, next, lease));
    drop(state);
    quiet().await;
    assert_eq!(admitted.history().ledger.used(), 0, "memory is kept");
}

/// What a run and its outcome copy of a compact value that is far larger
/// decoded is charged before it is copied, and so is the decision handed to
/// delivery: without memory for them nothing is copied and the execution can
/// go on once there is. Everything is returned with the last holder.
///
/// # Panics
/// Panics when a copy is made without its memory, is charged only as it is
/// encoded, or stays charged.
#[tokio::test(start_paused = true)]
async fn copies_of_a_compact_value_are_charged_as_decoded() {
    let items = 100_000;
    let decoded = items as u64 * size_of::<Value>() as u64;
    let admitted = Admitted::new();
    let ledger = &admitted.history().ledger;
    let (state, _lease) = admitted.claim();
    let step = attempt("a");
    state.begin(&step).expect("it begins");
    let InvocationSettlement::Action { mut result, .. } = succeeded("a", 1) else {
        panic!("an action");
    };
    result.output = Some(json!(vec![0; items]));
    let settlement = InvocationSettlement::Action {
        result,
        sources: std::collections::BTreeSet::new(),
    };
    state.settle(&step, settlement.into()).expect("it settles");
    assert!(ledger.used() >= 2 * decoded, "its own copies");
    persisted(&state).await.expect("it is selected");
    drop(state);
    quiet().await;
    assert_eq!(ledger.used(), 0, "a finished claim keeps memory");

    admitted.queue.expire();
    let (state, _lease) = admitted.claim();
    let state = Arc::new(state);
    let recovered = ledger.used();
    assert!(recovered >= decoded, "recovered as encoded: {recovered}");
    let graph = || {
        Dispatcher::graph(
            Arc::<MemoryScope>::default(),
            DriftChecks::default(),
            BlockClock::default(),
            false,
        )
    };
    let elsewhere = ledger.try_charge(ledger.available() - decoded);
    let elsewhere = elsewhere.expect("free memory");
    let refused = state.restore(graph());
    assert!(matches!(refused, Err(EngineError::Busy(_))));
    drop(elsewhere);
    assert_eq!(ledger.used(), recovered, "a refusal keeps memory");
    let restored = state.restore(graph()).expect("there is memory");
    assert!(ledger.used() >= recovered + 2 * decoded, "copied uncharged");
    drop(restored);
    assert_eq!(ledger.used(), recovered);

    let invocations = state.snapshot().invocations;
    let Some(InvocationSettlement::Action { result, .. }) = &invocations[0].settlement else {
        panic!("it settled");
    };
    let outcome = ExecutedOutcome {
        verdict: VerificationVerdict::Passed,
        requirements: Vec::new(),
        steps: vec![(**result).clone()],
        evidence: BTreeMap::new(),
    };
    let decision = state.select(outcome.into(), chrono::Utc::now());
    let decision = decision.expect("it is decided");
    persisted(&state).await.expect("the decision is selected");
    let delivering = ledger.used();
    let again = state.decision().expect("it is decided");
    assert!(ledger.used() >= delivering + decoded, "another copy");
    drop(again);
    assert_eq!(ledger.used(), delivering);
    drop(state);
    quiet().await;
    assert!(ledger.used() >= decoded, "delivery still holds it");
    drop(decision);
    assert_eq!(ledger.used(), 0, "memory is kept");
}
