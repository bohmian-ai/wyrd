//! What a fresh worker makes of an execution another left behind: interrupted
//! attempts, unusable histories, open waits, selected endings and lost leases.

use wyrd_runtime::resources::ByteCharge;

use super::*;
use crate::claim::{EXECUTION_TIMED_OUT, STATE_INCOMPATIBLE};
use crate::progress::ClaimRecording as _;

/// A worker may die at any selection of an execution: before its batch is
/// acknowledged, after that but before it is selected, or right after. The
/// fresh worker resumes exactly the pair the row holds. It never asks again
/// for an answer that pair holds, may repeat one it does not under the next
/// attempt, keeps what was spent, given back and scheduled, and settles once.
/// From a pair that holds no unanswered attempt it asks exactly what an
/// uninterrupted worker still would, in its order and within its budgets,
/// also once a refused attempt was given back and made again.
///
/// # Panics
/// Panics when progress settles before it is selected, a selected answer is
/// asked for again, spend or a scheduling decision is lost, or an unselected
/// batch is continued.
#[tokio::test(start_paused = true)]
async fn any_interruption_resumes_the_selected_pair() {
    for (spec, busy) in [(dependent(), None), (scheduled(), Some("each[1]"))] {
        let cards = registered(spec);
        let whole = uninterrupted(&cards, Agents::refusing(busy)).await;
        assert!(whole.selections > 4, "{} selections", whole.selections);
        let given_back = |spent: &&Spent| spent.2;
        assert_eq!(
            whole.spent.iter().filter(given_back).count(),
            usize::from(busy.is_some())
        );
        let mut halfway = 0;
        for cut in 1..=whole.selections {
            for (point, delivery) in [
                ("unacknowledged", None),
                ("unselected", Some(Delivery::Stalls)),
                ("selected", Some(Delivery::AppliedThenStalls)),
            ] {
                let case = format!("{point} at {cut}, refusing {busy:?}");
                let held = interrupted(&case, &cards, &whole, busy, cut, delivery).await;
                let answered = held.invocations.iter().any(|it| it.settlement.is_some());
                halfway += usize::from(answered && held.terminal.is_none());
            }
        }
        assert!(halfway > 0, "no pair held an answer and unfinished work");
    }
}

/// Stop the worker of one execution of `cards` at its selection `cut`, as
/// `delivery` leaves it, or before that batch is acknowledged without one;
/// run a fresh worker to the end; and return the state it resumed. Either
/// worker is refused capacity by `busy` when no given-back attempt shows it
/// already was.
///
/// # Panics
/// As [`any_interruption_resumes_the_selected_pair`].
async fn interrupted(
    case: &str,
    cards: &Cards,
    whole: &Whole,
    busy: Option<&'static str>,
    cut: usize,
    delivery: Option<Delivery>,
) -> ExecutionState {
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    let answered = std::iter::repeat_n(Delivery::Answered, cut - 1);
    if delivery.is_none() {
        let release = &recording.history.appends.release;
        release.forget_permits(Semaphore::MAX_PERMITS);
        release.add_permits(cut - 1);
    }
    queue.deliver_next(answered.chain(delivery));
    let agents = Agents::refusing(busy);
    let reached = |recording: &MemoryRecording, queue: &MemoryQueue| {
        let settled = queue.settled();
        let deferrals = settled
            .iter()
            .filter(|ended| matches!(ended, ClaimSettlement::Requeue(Requeue::Defer(_))));
        assert_eq!(
            queue.offers(),
            deferrals.count(),
            "{case}: an ending outran its progress"
        );
        recording.history.appends.offered().len() == cut && queue.delivered()
    };
    let crashed = Crashed::when(cards, agents, true, recording, queue, reached).await;
    let selections = cut - usize::from(delivery != Some(Delivery::AppliedThenStalls));
    assert_eq!(crashed.advances.len(), selections, "{case}");
    if selections > 0 {
        let last = advanced(&crashed.advances, crashed.input);
        assert_eq!(last, crashed.selected(), "{case}");
    }

    let restarted = crashed.restarted();
    let (recording, queue) = &restarted;
    let selected = crashed.selected();
    let held = recording.history.inspect(crashed.key, selected);
    let held = held.expect("the selected history reads").state;
    let refused = held.invocations.iter().any(|record| record.released);
    let after = Agents::refusing(busy.filter(|_| !refused));
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    complete(&engine, &MemoryWorker::new(recording, cards, &after, true)).await;

    let settled = |record: &&InvocationRecord| record.settlement.is_some();
    for (asked, attempt) in after.calls() {
        let same = |record: &&InvocationRecord| label(&record.producer) == asked;
        let mut earlier = held.invocations.iter().filter(same);
        assert!(
            !earlier.clone().any(|record| settled(&record)),
            "{case}: {asked} was answered"
        );
        let spent = earlier.rfind(|record| !record.released);
        let next = spent.map_or(1, |record| record.producer.attempt + 1);
        // A check's attempt is not told to its tools.
        assert!(attempt == 0 || attempt == next, "{case}: {asked} {attempt}");
    }
    let clean = held
        .invocations
        .iter()
        .all(|record| settled(&record) || record.released);
    if clean {
        let whole_calls = whole.agents.calls();
        let is_agent = |record: &&InvocationRecord| {
            let label = label(&record.producer);
            whole_calls.iter().any(|(called, _)| *called == label)
        };
        // An answered invocation asked twice, a refused one only for its tool.
        let made: Vec<_> = held.invocations.iter().filter(is_agent).collect();
        let asked: usize = made.iter().map(|it| 2 - usize::from(it.released)).sum();
        assert_eq!(after.calls(), whole_calls[made.len()..], "{case}");
        assert_eq!(after.requests(), whole.agents.requests()[asked..], "{case}");
        assert_eq!(outcome(recording), whole.outcome, "{case}");
    }
    if held.terminal.is_some() {
        after.assert_idle(case);
        assert_eq!(queue.advances(), [], "{case}: a decision was made twice");
        return held;
    }
    let last = advanced(&queue.advances(), selected);
    let finally = recording.history.inspect(crashed.key, last);
    let finally = finally.expect("the final history reads").state;
    assert!(
        finally.invocations.len() >= held.invocations.len(),
        "{case}"
    );
    for (then, now) in held.invocations.iter().zip(&finally.invocations) {
        if settled(&then) || then.released {
            assert_eq!(then, now, "{case}");
        }
        assert_eq!(then.producer, now.producer, "{case}");
        assert_eq!(now.tool_calls_spent, then.tool_calls_spent, "{case}");
    }
    assert!(finally.controls.starts_with(&held.controls), "{case}");
    if clean {
        assert_eq!(spent(&finally.invocations), whole.spent, "{case}");
        assert_eq!(finally.controls, whole.controls, "{case}");
    }
    held
}

/// An attempt cut off after two of its three tool calls leaves its successor
/// exactly what was left. With a retry, that is the second attempt, one tool
/// call and a refusal of the next, and of the three Agent invocations one for
/// `next` and none for `last`. Without one, the step fails unasked and `last`
/// gets the invocation it did not make.
///
/// # Panics
/// Panics when a retry is skipped or added, a tool call is given back or
/// taken, or the Agent budget forgets or repeats the interrupted attempt.
#[tokio::test(start_paused = true)]
async fn an_interrupted_attempt_leaves_exactly_what_it_did_not_spend() {
    for retries in [1, 0] {
        let case = &format!("retries: {retries}");
        let cards = registered(probing(retries));
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let agents: Arc<Agents> = Arc::default();
        let asked = Arc::clone(&agents);
        // Its third request is still unanswered, a second after its spend.
        let crashed = Crashed::when(&cards, agents, false, recording, queue, |_, _| {
            asked.requests().len() == 3
        })
        .await;
        assert_eq!(crashed.agents.calls(), [("probe".to_owned(), 1)], "{case}");
        assert_eq!(crashed.agents.reads(), 2, "{case}");
        let (recording, queue) = crashed.restarted();
        let selected = |pointer| {
            let history = recording.history.inspect(crashed.key, pointer);
            history.expect("the selected history reads").state
        };
        let probe = |attempt, spent| {
            let step = TaskId::new("probe").expect("task id");
            (Producer::plain(&step, attempt), spent, false)
        };
        let held = selected(crashed.selected()).invocations;
        assert_eq!(held.iter().filter(|it| it.settlement.is_some()).count(), 0);
        let probes = |invocations: &[InvocationRecord]| {
            let mut spent = spent(invocations);
            spent.retain(|spent| spent.0.step_id.as_str() == "probe");
            spent
        };
        assert_eq!(probes(&held), [probe(1, 2)], "{case}");

        let after = Arc::new(Agents::default());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let worker = MemoryWorker::new(&recording, &cards, &after, true);
        complete(&engine, &worker).await;

        let mut calls = after.calls();
        calls.sort();
        let requests = after.requests();
        let probed = requests.iter().filter(|it| it.contains("Probe ")).count();
        let finally = selected(advanced(&queue.advances(), crashed.selected()));
        let outcome = &recording.results.accepted()[0].outcome;
        let step = |id: &str| {
            let step = outcome.steps.iter().find(|step| step.id.as_str() == id);
            let step = step.expect("a step");
            let reason = step.reason.clone().unwrap_or_default();
            (step.status, step.attempts, reason)
        };
        let called = |step: &str, attempt| (step.to_owned(), attempt);
        assert_eq!(step("next").0, StepStatus::Succeeded, "{case}");
        let (status, attempts, reason) = step("probe");
        let last = step("last");
        assert_eq!(status, StepStatus::Failed, "{case}");
        // `next`, and `last` when it runs, read once and ask twice.
        assert_eq!((after.reads(), requests.len()), (2, 4), "{case}");
        if retries == 1 {
            assert_eq!(calls, [called("next", 1), called("probe", 2)], "{case}");
            assert_eq!((attempts, probed), (2, 2), "{case}");
            let refused = "WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED";
            assert!(reason.starts_with(refused), "{case}: {reason}");
            assert_eq!(probes(&finally.invocations), [probe(1, 2), probe(2, 3)]);
            assert_eq!((last.0, last.1), (StepStatus::Failed, 0), "{case}");
            assert!(last.2.contains("max_agent_invocations"), "{}", last.2);
        } else {
            assert_eq!(calls, [called("last", 1), called("next", 1)], "{case}");
            assert_eq!((attempts, probed), (1, 0), "{case}");
            assert!(reason.contains("interrupted"), "{case}: {reason}");
            assert_eq!(probes(&finally.invocations), [probe(1, 2)], "{case}");
            assert_eq!(last.0, StepStatus::Succeeded, "{case}");
        }
    }
}

/// Inspection and recovery of one stored history agree: a read that fails,
/// wherever it does and even after its last frame, gives neither a history
/// nor keeps any of its bytes, and once it succeeds both hold the same state.
///
/// # Panics
/// Panics when either uses an interrupted read, keeps memory for it, or reads
/// another history than the other.
#[tokio::test(start_paused = true)]
async fn inspection_and_recovery_refuse_the_same_interrupted_reads() {
    let cards = registered(dependent());
    let crashed = Crashed::parking(&cards).await;
    let (key, selected) = (crashed.key, crashed.selected());
    let (recording, queue) = crashed.restarted();
    let history = &recording.history;
    tokio::time::advance(LEASE).await;
    let (lease, queued) = queue.try_claim().expect("the lease expired");
    let worker = MemoryWorker::new(&recording, &cards, &Arc::default(), true);
    let host = worker.host(&lease, &queued);
    let identity = &cards.row.identity;
    let recover = async || {
        let facts = worker.facts(&queued);
        let system = cards.row.attribution.act_principal_id;
        let cards = Some((&identity.verifier, &identity.subject));
        host.recording().recover(&host, &facts, system, cards).await
    };

    history.interrupted.store(true, Ordering::SeqCst);
    for oldest in 0..=selected.revision + 1 {
        history.hide(|frame| frame.header.pointer.revision < oldest);
        let inspected = history.inspect(key, selected).map(|_| ());
        let recovered = recover().await.map(|_| ());
        for (reader, read) in [("inspection", inspected), ("recovery", recovered)] {
            assert!(
                matches!(&read, Err(StateError::Unavailable(why)) if why == "interrupted"),
                "{reader} interrupted at {oldest}: {read:?}"
            );
        }
        assert_eq!(history.ledger.used(), 0, "a partial read is kept");
    }

    history.interrupted.store(false, Ordering::SeqCst);
    history.hide(|_| false);
    let inspected = history.inspect(key, selected).expect("it reads");
    let recovered = recover().await.expect("it recovers");
    assert_eq!(recovered.state, inspected.state);
    assert_eq!(recovered.origin, inspected.admission);
    assert_eq!(recovered.position.selected(), selected);
    assert_eq!(inspected.chain.selected(), selected);
}

/// What a test does to the stored history that `selected` ends before a claim
/// reads it, returning the memory it takes from the process.
type Fault = fn(history: &MemoryHistory, selected: Pointer) -> Option<ByteCharge>;

/// Every way a selected history can be unusable, and the code it defers with.
///
/// # Panics
/// A fault panics when the storage is poisoned or the selected frame is
/// absent.
fn faults() -> [(&'static str, &'static str, Fault); 6] {
    /// A changed copy of the frame `selected` ends in.
    fn changed(
        frames: &[Frame<'static>],
        selected: Pointer,
        change: impl FnOnce(&mut Frame<'static>),
    ) -> Frame<'static> {
        let mut own = frames.iter();
        let own = own.rfind(|frame| frame.header.pointer == selected);
        let mut frame = own.expect("the selected frame").clone();
        change(&mut frame);
        frame
    }
    [
        ("no input", STATE_UNAVAILABLE, |history, _| {
            history.hide(|frame| frame.header.parent.is_none());
            None
        }),
        (
            "no middle revision",
            STATE_UNAVAILABLE,
            |history, selected| {
                history.hide(|frame| frame.header.pointer.revision == selected.revision - 1);
                None
            },
        ),
        (
            "a read that fails after its last frame",
            STATE_UNAVAILABLE,
            |history, _| {
                history.interrupted.store(true, Ordering::SeqCst);
                None
            },
        ),
        (
            "a conflicting copy",
            STATE_UNAVAILABLE,
            |history, selected| {
                let mut frames = history.frames.lock().expect("frames");
                let conflicting = changed(&frames, selected, |frame| frame.bytes.to_mut()[9] ^= 1);
                frames.push(conflicting);
                None
            },
        ),
        ("a newer format", STATE_INCOMPATIBLE, |history, selected| {
            let mut frames = history.frames.lock().expect("frames");
            let newer = changed(&frames, selected, |frame| frame.header.format += 1);
            frames.retain(|frame| frame.header.pointer != selected);
            frames.push(newer);
            None
        }),
        ("memory pressure", RUNTIME_BUSY, |history, _| {
            Some(history.ledger.charge_infallible(u64::MAX - 64))
        }),
    ]
}

/// A selected history that cannot be verified lets nothing run: it defers
/// under the code its cause has, on the final attempt, with time left and
/// past the deadline alike. Restoring the original bytes while time remains
/// lets the same claim path continue from the selected answer; restoring them
/// later times the execution out without a call. A healthy execution beside
/// it completes.
///
/// # Panics
/// Panics when an unusable history has an effect, spends an attempt, extends
/// the deadline, blocks its peer, or does not recover.
#[tokio::test(start_paused = true)]
async fn an_unusable_history_defers_until_its_bytes_return() {
    let cards = registered(dependent());
    let whole = uninterrupted(&cards, Arc::default()).await;
    for (case, code, fault) in faults() {
        for expires in [false, true] {
            let case = &format!("{case}, expires: {expires}");
            let crashed = Crashed::parking(&cards).await;
            let mut restarted = crashed.restarted();
            restarted.1.executions.lock().expect("queue").queued[0].attempts = ATTEMPTS - 1;
            let pressure = fault(&restarted.0.history, crashed.selected());
            deferred(case, code, &cards, &restarted).await;
            assert!(
                crashed.row.admitted.elapsed() < TIMEOUT,
                "{case}: no time remained at the first deferral"
            );
            if expires {
                tokio::time::advance(TIMEOUT).await;
                deferred(case, code, &cards, &restarted).await;
            }

            // Nothing but the original bytes returns.
            drop(pressure);
            restarted.0 = answering(crashed.frames.clone());
            if !expires {
                resumed(case, &cards, &whole, &crashed, &restarted).await;
                continue;
            }
            let (recording, queue) = &restarted;
            queue.executions.lock().expect("queue").settled.clear();
            let agents = Arc::new(Agents::default());
            let engine = VerificationEngine::new((), recording.clone(), queue.clone());
            let worker = MemoryWorker::new(recording, &cards, &agents, true);
            run_until(&engine, &worker, case, || !queue.settled().is_empty()).await;
            agents.assert_idle(case);
            assert_eq!(recording.results.offered().len(), 0, "{case}");
            let settled = queue.settled();
            let [ClaimSettlement::Terminate(status, _)] = &settled[..] else {
                panic!("{case}: {settled:?}");
            };
            assert_eq!(*status, VerificationExecutionStatus::TimedOut, "{case}");
        }
    }

    let crashed = Crashed::parking(&cards).await;
    let selected = crashed.selected();
    let (recording, queue) = crashed.restarted();
    recording
        .history
        .hide(|frame| frame.header.pointer == selected);
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    submit(&engine, &cards);
    let agents = Arc::new(Agents::default());
    let worker = MemoryWorker::new(&recording, &cards, &agents, true);
    let stop = CancellationToken::new();
    let ended = async {
        until("the healthy peer", || {
            !recording.results.accepted().is_empty()
        })
        .await;
        stop.cancel();
    };
    tokio::join!(engine.run_worker(&worker, stop.clone()), ended);
    assert_eq!(recording.results.accepted().len(), 1);
    let steps = ["review", "publish"].map(|step| (step.to_owned(), 1));
    assert_eq!(agents.calls(), steps, "only the healthy peer ran");
}

/// An execution cancelled while its selected history is unusable stays
/// cancelled, whether its claim is offering the deferral or still reading:
/// once every original byte is back, nothing dispatches, judges, advances or
/// settles it.
///
/// # Panics
/// Panics when the cancelled execution runs, changes or settles.
#[tokio::test(start_paused = true)]
async fn cancellation_outlasts_an_unusable_history() {
    let cards = registered(dependent());
    for reading in [false, true] {
        let case = if reading { "reading" } else { "deferring" };
        let crashed = Crashed::parking(&cards).await;
        let (recording, queue) = crashed.restarted();
        let history = &recording.history;
        if reading {
            history.answering.forget_permits(Semaphore::MAX_PERMITS);
        } else {
            history.hide(|frame| frame.header.parent.is_none());
            queue.fail_next(usize::MAX);
        }
        let agents = Arc::new(Agents::default());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        let stop = CancellationToken::new();
        let cancelled = async {
            until(case, || {
                !worker.held.lock().expect("held leases").is_empty()
            })
            .await;
            tokio::time::sleep(POLL).await;
            assert_eq!(queue.offers() > 0, !reading, "{case}");
            queue.cancel(crashed.key);
            // The renewal finds the lease gone before the bytes return.
            tokio::time::sleep(LEASE).await;
            queue.fail_next(0);
            history.hide(|_| false);
            if reading {
                history.answering.add_permits(Semaphore::MAX_PERMITS);
            }
            tokio::time::sleep(LEASE * 2).await;
            stop.cancel();
        };
        tokio::join!(engine.run_worker(&worker, stop.clone()), cancelled);

        assert!(crashed.row.admitted.elapsed() < TIMEOUT, "{case}: expired");
        agents.assert_idle(case);
        assert_eq!(history.appends.offered().len(), 0, "{case}");
        assert_eq!(recording.results.offered().len(), 0, "{case}");
        assert_eq!(queue.advances(), [], "{case}");
        assert_eq!(queue.settled(), [], "{case}");
        let kept = queue.executions.lock().expect("queue").queued[0].clone();
        assert!(kept.cancelled, "{case}");
        assert_eq!(kept.selected, crashed.row.selected, "{case}");
    }
}

/// A verified history continues only for the Verifier and subject it was
/// admitted for. A claim of the same execution that would run either other
/// Card defers with nothing dispatched, recorded or decided, and one naming
/// the admitted Cards then continues normally.
///
/// # Panics
/// Panics when another Card runs, advances or ends the execution, or the
/// admitted ones do not continue it.
#[tokio::test(start_paused = true)]
async fn a_history_continues_only_for_the_cards_it_was_admitted_for() {
    let cards = registered(dependent());
    let whole = uninterrupted(&cards, Arc::default()).await;
    let crashed = Crashed::parking(&cards).await;
    let restarted = crashed.restarted();
    let mut verifier = cards.clone();
    verifier.row.identity.verifier = reference("Verifier");
    let mut subject = cards.clone();
    subject.row.identity.subject = reference("Service");
    for (case, other) in [("another Verifier", verifier), ("another subject", subject)] {
        assert_ne!(other.row.identity, cards.row.identity, "{case}");
        deferred(case, STATE_UNAVAILABLE, &other, &restarted).await;
    }
    resumed("the admitted Cards", &cards, &whole, &crashed, &restarted).await;
}

/// A claim of a spent execution whose history cannot be read keeps its lease
/// rather than ending the execution falsely, and one that can read it ends it
/// without a call.
///
/// # Panics
/// Panics when the unreadable execution settles, or the readable one runs.
#[tokio::test(start_paused = true)]
async fn an_exhausted_claim_waits_for_its_history() {
    let cards = registered(dependent());
    let crashed = Crashed::parking(&cards).await;
    let (recording, queue) = crashed.restarted();
    queue.executions.lock().expect("queue").queued[0].attempts = ATTEMPTS;
    recording.history.interrupted.store(true, Ordering::SeqCst);
    let agents = Arc::new(Agents::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let worker = MemoryWorker::new(&recording, &cards, &agents, true);
    let stop = CancellationToken::new();
    let ended = async {
        tokio::time::sleep(LEASE * 3).await;
        assert_eq!(queue.offers(), 0, "the unreadable execution settled");
        recording.history.interrupted.store(false, Ordering::SeqCst);
        until("the end", || !queue.settled().is_empty()).await;
        stop.cancel();
    };
    tokio::join!(engine.run_worker(&worker, stop.clone()), ended);
    agents.assert_idle("exhausted");
    let settled = queue.settled();
    assert!(
        matches!(
            settled[..],
            [ClaimSettlement::Terminate(
                VerificationExecutionStatus::Errored,
                _
            )]
        ),
        "{settled:?}"
    );
}

/// An execution suspended on an approval and a deferred input wakes in a
/// fresh worker only for what arrived. Until something does, another claim
/// changes nothing; the evidence ends exactly its own wait and keeps its
/// identity; and the approval keeps the one issued when it was first reached.
/// No step is asked twice, and what the first worker's step was derived from
/// can still be cited in the last.
///
/// # Panics
/// Panics when a wait returns or is lost, an identity changes, or a step is
/// repeated or never woken.
#[tokio::test(start_paused = true)]
async fn a_suspended_execution_wakes_only_for_what_arrived() {
    let (cards, ci) = (registered(suspended()), EvidenceId::new_v7());
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let key = submit(&engine, &cards);
    let approval = json!(approval_id(key.execution, &sign_off()));
    let mut stored = (recording, queue);
    let mut before: Option<ExecutionState> = None;
    for (case, evidence, approved, called) in [
        ("first", None, false, &[("review", 1)][..]),
        ("nothing arrived", None, false, &[]),
        ("the evidence arrived", Some(ci), false, &[("inspect", 1)]),
        ("nothing else arrived", Some(ci), false, &[]),
        (
            "the approval arrived",
            Some(ci),
            true,
            &[("publish", 1), ("cited", 0)],
        ),
    ] {
        let row = stored.1.executions.lock().expect("queue").queued[0].clone();
        let frames = stored.0.history.frames.lock().expect("frames").clone();
        stored = (answering(frames), MemoryQueue::default());
        let (recording, queue) = &stored;
        queue.executions.lock().expect("queue").queued = vec![row];
        let start = queue.selected(key);
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let agents = Arc::new(Agents::default());
        let mut worker = MemoryWorker::new(recording, &cards, &agents, approved);
        Arc::get_mut(&mut worker).expect("not shared yet").ci = evidence;
        run_until(&engine, &worker, case, || !queue.settled().is_empty()).await;

        let calls: Vec<_> = called
            .iter()
            .map(|(asked, attempt)| ((*asked).to_owned(), *attempt))
            .collect();
        assert_eq!(agents.calls(), calls, "{case}");
        let advances = queue.advances();
        let selected = advances.last().map_or(start, Selection::next);
        let state = recording.history.inspect(key, selected);
        let state = state.expect("the selected history reads").state;
        assert_eq!(state.approvals.len(), 1, "{case}");
        assert_eq!(json!(state.approvals[0].approval_id), approval, "{case}");
        assert_eq!(
            state.evidence.values().copied().collect::<Vec<_>>(),
            evidence.into_iter().collect::<Vec<_>>(),
            "{case}"
        );
        let waits = usize::from(evidence.is_none());
        assert_eq!(
            (state.waiting.len(), state.input_waits.len()),
            (waits, waits),
            "{case}"
        );
        if called.is_empty() {
            assert_eq!(Some(&state), before.as_ref(), "{case}");
            assert_eq!(advances, [], "{case}");
        }
        let settled = queue.settled();
        let parked = matches!(settled[0], ClaimSettlement::Requeue(Requeue::Park(_)));
        assert_eq!(parked, !approved, "{case}: {settled:?}");
        before = Some(state);
    }
    let outcome = &stored.0.results.accepted()[0].outcome;
    assert_eq!(
        outcome.verdict,
        wyrd_spec::verification::VerificationVerdict::Passed
    );
    let signed = outcome.steps.iter().find(|it| it.id == sign_off().step);
    let signed = signed.and_then(|step| step.output.as_ref());
    let signed = signed.expect("a receipt");
    assert_eq!(signed["approval_id"], approval);
    // `review` settled four workers ago; only its restored sources reach
    // `answer`.
    let cited = &outcome.requirements[1].result;
    let slots: Vec<_> = cited.citations.iter().map(|it| it.slot.as_str()).collect();
    assert_eq!(slots, ["answer"], "{:?}", cited.rejected_citations);
}

/// The Files a dead worker published are its execution's for good: the fresh
/// worker stores nothing and does not ask for a draft again, and each receipt
/// keeps the producer, order, call, charge and exact File it had in memory. When the
/// source of its tools was revoked meanwhile, the next step's call is refused
/// before anything upstream is asked and the receipts are still untouched.
///
/// # Panics
/// Panics when a draft is repeated, a File is stored again, a receipt
/// changes, or a revoked source is reached.
#[tokio::test(start_paused = true)]
async fn a_publication_outlives_its_worker_and_its_source() {
    let cards = registered(publishing());
    let crashed = Crashed::parking(&cards).await;
    assert_eq!(crashed.agents.writes.load(Ordering::SeqCst), 2);
    let live = crashed.live.as_ref().expect("live state");
    let original = &live.publications;
    assert_eq!(original.len(), 2);
    assert!(original[0].sequence < original[1].sequence);
    for (accepted, (step, upload, charge)) in original
        .iter()
        .zip([("draft", "upload-0", 10), ("append", "upload-1", 20)])
    {
        let producer = Producer::plain(&TaskId::new(step).expect("task id"), 1);
        let (publication, object) = report(producer, upload);
        assert_eq!(accepted.publication, publication, "{step}");
        assert_eq!(accepted.objects, [object], "{step}");
        assert_eq!(accepted.retained_bytes, charge, "{step}");
        assert_eq!(accepted.call_id, "call", "{step}");
    }
    for revoked in [false, true] {
        let case = &format!("revoked: {revoked}");
        let (recording, queue) = crashed.restarted();
        let selected = |pointer| {
            let history = recording.history.inspect(crashed.key, pointer);
            history.expect("the selected history reads").state
        };
        let held = selected(crashed.selected()).publications;
        assert_eq!(held, *original, "{case}");

        let after = Arc::new(Agents {
            revoked,
            ..Agents::default()
        });
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        complete(
            &engine,
            &MemoryWorker::new(&recording, &cards, &after, true),
        )
        .await;
        assert_eq!(after.calls(), [("announce".to_owned(), 1)], "{case}");
        assert_eq!(after.writes.load(Ordering::SeqCst), 0, "{case}");
        let upstream = (after.requests().len(), after.reads());
        assert_eq!(upstream, if revoked { (0, 0) } else { (2, 1) }, "{case}");
        let finally = selected(advanced(&queue.advances(), crashed.selected()));
        assert_eq!(finally.publications, *original, "{case}");
        let announced = &recording.results.accepted()[0].outcome.steps[3];
        assert_eq!(announced.status == StepStatus::Failed, revoked, "{case}");
    }
}

/// A decision selected before its worker died is delivered as it was made,
/// bit for bit, by a claim with no time and no attempt left whose Verifier
/// now reads otherwise: nothing is evaluated, asked or recorded again, and an
/// inspection reads the same value.
///
/// # Panics
/// Panics when any part of the decision changes, an omission becomes a
/// `null` or the reverse, or anything runs.
#[tokio::test(start_paused = true)]
async fn a_selected_decision_is_delivered_exactly_as_it_was_made() {
    let mut cards = registered(scheduled());
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    let live = recording.clone();
    live.results.release.forget_permits(Semaphore::MAX_PERMITS);
    let agents = Arc::default();
    let crashed = Crashed::when(
        &cards,
        agents,
        true,
        recording,
        queue,
        |recording, queue| {
            assert_eq!(queue.offers(), 0, "the claim settled");
            !recording.results.offered().is_empty()
        },
    )
    .await;
    // The value the dead worker held, which no decoder has seen.
    let [original] = &live.results.offered()[..] else {
        panic!("one decision");
    };
    let outcome = &original.outcome;
    let step = |id: &str| outcome.steps.iter().find(|step| step.id.as_str() == id);
    let step = |id| step(id).expect("a step");
    assert_eq!(step("skipped").status, StepStatus::Skipped);
    assert_eq!(step("skipped").output, None);
    assert_eq!(step("nothing").output, Some(Value::Null));
    assert!(step("last").provenance.is_some());
    assert!(!step("last").tool_calls.is_empty());
    let approval = json!(approval_id(crashed.key.execution, &sign_off()));
    let signed = step("sign-off").output.as_ref().expect("a receipt");
    assert_eq!(signed["approval_id"], approval);
    assert_eq!(outcome.requirements[1].result.actual, Some(Value::Null));
    assert_eq!(outcome.requirements[2].result.citations.len(), 1);

    cards.spec = registered(answer_is_one()).spec;
    let (recording, queue) = crashed.restarted();
    queue.executions.lock().expect("queue").queued[0].attempts = ATTEMPTS;
    tokio::time::advance(TIMEOUT * 2).await;
    let after = Arc::new(Agents::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    complete(
        &engine,
        &MemoryWorker::new(&recording, &cards, &after, true),
    )
    .await;

    after.assert_idle("decided");
    assert_eq!(recording.history.appends.offered().len(), 0);
    assert_eq!(
        queue.settled(),
        [ClaimSettlement::Complete(original.result_id)]
    );
    let inspected = recording.history.inspect(crashed.key, crashed.selected());
    let inspected = inspected
        .expect("the selected history reads")
        .state
        .terminal;
    let recovered = recording.results.accepted();
    let written =
        |decision: &TerminalSelection| serde_json::to_string(decision).expect("it encodes");
    for (reader, read) in [
        ("recovery", recovered),
        ("inspection", inspected.into_iter().collect()),
    ] {
        let [read] = read.as_slice() else {
            panic!("{reader}: one decision");
        };
        assert_eq!(read, original, "{reader}");
        assert_eq!(written(read), written(original), "{reader}");
    }
}

/// An execution that ended without an outcome ends the same way in the claim
/// after its worker died: the status, sanitized error and time the dead
/// worker held in memory, although its provider would now answer, and no
/// judgment.
///
/// # Panics
/// Panics when the failure changes, a result is recorded, or anything runs.
#[tokio::test(start_paused = true)]
async fn a_selected_failure_never_becomes_a_judgment() {
    let mut spec = dependent();
    spec["limits"]["timeout_seconds"] = json!(5);
    let (cards, began) = (registered(spec), chrono::Utc::now());
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    queue.fail_next(usize::MAX);
    let agents = Arc::new(Agents {
        stall: true,
        ..Agents::default()
    });
    let crashed = Crashed::when(&cards, agents, true, recording, queue, |_, queue| {
        queue.offers() > 0
    })
    .await;
    // The value the dead worker held, which no decoder has seen.
    let live = crashed.live.as_ref().expect("live state");
    let original = live.failure.clone().expect("a failure");
    assert_eq!(original.status, VerificationExecutionStatus::TimedOut);
    let deadline = "the Verifier exceeded its execution deadline";
    assert_eq!(original.error.code, EXECUTION_TIMED_OUT);
    assert_eq!(original.error.message, deadline);
    assert!((began..=chrono::Utc::now()).contains(&original.ended_at));

    let (recording, queue) = crashed.restarted();
    let after = Arc::new(Agents::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let worker = MemoryWorker::new(&recording, &cards, &after, true);
    run_until(&engine, &worker, "the end", || !queue.settled().is_empty()).await;
    after.assert_idle("failed");
    let inspected = recording.history.inspect(crashed.key, crashed.selected());
    let inspected = inspected.expect("the selected history reads").state;
    assert_eq!(inspected.failure.as_ref(), Some(&original));
    assert_eq!(inspected.terminal, None);
    let ended = ClaimSettlement::Terminate(original.status, original.error);
    assert_eq!(queue.settled(), [ended]);
    assert_eq!(recording.results.offered().len(), 0);
    assert_eq!(queue.advances(), []);
}

/// While the batch holding its decision is slow, an execution uses no compute
/// and keeps its claim: the lease is renewed past its length and nothing is
/// delivered or settled. The decision counts only if the claim still holds
/// the execution once the batch is durable. After a cancellation, noticed or
/// not, or a takeover it is neither selected, delivered nor settled.
///
/// # Panics
/// Panics when compute outlives the graph, the claim is given up, or a
/// decision that lost its execution takes effect.
#[tokio::test(start_paused = true)]
async fn a_slow_decision_keeps_its_claim_without_compute() {
    let cards = registered(dependent());
    let whole = uninterrupted(&cards, Arc::default()).await;
    for ending in ["held", "cancelled", "seen cancelled", "taken over"] {
        let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
        let appends = &recording.history.appends;
        appends.release.forget_permits(Semaphore::MAX_PERMITS);
        appends.release.add_permits(whole.selections - 1);
        let agents = Arc::new(Agents::default());
        let engine = VerificationEngine::new((), recording.clone(), queue.clone());
        let key = submit(&engine, &cards);
        let worker = MemoryWorker::new(&recording, &cards, &agents, true);
        let stop = CancellationToken::new();
        let slow = async {
            until("the held decision", || {
                appends.offered().len() == whole.selections
            })
            .await;
            tokio::time::sleep(LEASE * 2).await;
            assert_eq!(agents.calls(), whole.agents.calls(), "{ending}");
            assert_eq!(worker.compute.available_permits(), 1, "{ending}: compute");
            let claims = || worker.held.lock().expect("held leases").len();
            assert_eq!(claims(), 1, "{ending}: the claim gave up its capacity");
            assert!(queue.try_claim().is_none(), "{ending}: the lease lapsed");
            assert_eq!(queue.offers(), 0, "{ending}: it settled too soon");
            assert_eq!(recording.results.offered().len(), 0, "{ending}");
            let _taken = match ending {
                "held" => None,
                "taken over" => {
                    queue.expire();
                    Some(queue.claim())
                }
                _ => {
                    queue.cancel(key);
                    None
                }
            };
            if ending == "seen cancelled" {
                until("the lost claim", || claims() == 0).await;
            }
            appends.release.add_permits(Semaphore::MAX_PERMITS);
            tokio::time::sleep(LEASE / 2).await;
            assert_eq!(claims(), 0, "{ending}: the claim never ended");
            stop.cancel();
        };
        tokio::join!(engine.run_worker(&worker, stop.clone()), slow);

        let won = usize::from(ending == "held");
        assert_eq!(
            queue.advances().len(),
            whole.selections - 1 + won,
            "{ending}"
        );
        assert_eq!(recording.results.offered().len(), won, "{ending}");
        assert_eq!(queue.settled().len(), won, "{ending}");
        assert_eq!(
            agents.calls(),
            whole.agents.calls(),
            "{ending}: it ran again"
        );
    }
}

/// A stopping worker keeps renewing the lease of a claim it is still
/// draining, so no other worker can take the execution, and ends that claim
/// unsettled once its lease is taken anyway.
///
/// # Panics
/// Panics when the draining claim's lease lapses, or the worker outlives or
/// settles a claim whose lease was taken.
#[tokio::test(start_paused = true)]
async fn a_draining_worker_renews_until_its_claims_end() {
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    let agents = Arc::new(Agents {
        stall: true,
        ..Agents::default()
    });
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let cards = registered(dependent());
    submit(&engine, &cards);
    let worker = MemoryWorker::new(&recording, &cards, &agents, false);
    let stop = CancellationToken::new();
    let stopping = stop.clone();
    let running = tokio::spawn(async move { engine.run_worker(&worker, stopping).await });
    until("the running step", || !agents.calls().is_empty()).await;

    stop.cancel();
    tokio::time::sleep(LEASE * 2).await;
    assert!(
        queue.try_claim().is_none(),
        "the draining claim's lease lapsed"
    );

    queue.expire();
    let mut taken = queue.claim();
    tokio::time::timeout(LEASE, running)
        .await
        .expect("the lost claim ends the drain")
        .expect("the worker returns");
    assert!(queue.settled().is_empty(), "the lost claim settled");
    assert_eq!(
        MemoryQueue::settle(&mut taken, &ClaimSettlement::Release).await,
        Ok(Settled::Released),
        "the new claim holds the execution"
    );
    agents.live.lock().expect("live state").take();
    assert_eq!(recording.history.ledger.used(), 0, "a drain keeps memory");
}

/// A claim that commits as its worker stops is given back unexecuted,
/// spending no attempt.
///
/// # Panics
/// Panics when the late claim runs, stays held, or spends an attempt.
#[tokio::test(start_paused = true)]
async fn a_claim_committed_after_stop_is_released_by_its_worker() {
    let (recording, queue) = (answering(Vec::new()), MemoryQueue::default());
    let agents = Arc::new(Agents::default());
    let engine = VerificationEngine::new((), recording.clone(), queue.clone());
    let cards = registered(dependent());
    submit(&engine, &cards);
    let worker = MemoryWorker::new(&recording, &cards, &agents, true);
    let claimed = || queue.executions.lock().expect("queue").queued[0].leased;
    let stop = CancellationToken::new();
    let stopping = async {
        while !claimed() {
            tokio::task::yield_now().await;
        }
        stop.cancel();
    };
    tokio::join!(engine.run_worker(&worker, stop.clone()), stopping);

    assert!(agents.calls().is_empty(), "the late claim ran");
    assert_eq!(queue.settled(), [ClaimSettlement::Release]);
    let executions = queue.executions.lock().expect("queue");
    let queued = &executions.queued[0];
    assert_eq!((queued.attempts, queued.token), (0, None));
}

/// A lease that expired before anyone reclaimed it is already lost: its token
/// can neither renew nor settle, and the execution goes to a fresh claim.
///
/// # Panics
/// Panics when the expired token still acts, or the fresh claim does not hold
/// the execution.
#[tokio::test(start_paused = true)]
async fn an_expired_unreclaimed_lease_cannot_renew_or_settle() {
    let queue = MemoryQueue::holding(QUEUED);
    let mut expired = queue.claim();
    tokio::time::advance(LEASE).await;

    assert!(!queue.renew(expired.token), "the expired lease renewed");
    assert_eq!(
        MemoryQueue::settle(&mut expired, &ClaimSettlement::Release).await,
        Ok(Settled::Stale)
    );
    assert!(queue.settled().is_empty(), "the expired lease settled");

    let mut fresh = queue.claim();
    assert!(queue.renew(fresh.token), "the fresh claim holds its lease");
    assert_eq!(
        MemoryQueue::settle(&mut fresh, &ClaimSettlement::Release).await,
        Ok(Settled::Released)
    );
}
