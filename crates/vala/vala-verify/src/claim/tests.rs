//! One claim over an in-memory host: a stored revision, a scripted engine
//! outcome, accepted approvals, held records and a fenced queue, with no
//! server.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore};
use vala_verify_eval::{Checkpoints as _, ExecError, ToolCallsOwner};
use wyrd_spec::ids::{ApprovalId, VerificationResultId};
use wyrd_spec::verification::execution::{
    ApprovalReceipt, ApprovalStatus, InputDeclaration, Producer,
};
use wyrd_spec::verification::state::{ExecutionState, TerminalFailure};
use wyrd_spec::verification::{TaskId, VerificationVerdict};

use super::*;
use crate::engine::tests::{MemoryLease, MemoryQueue, MemoryRecording};
use crate::state::tests::row;

/// The execution every claim here is of.
static ROW: LazyLock<StateRow> = LazyLock::new(row);

/// The Verifier every claim here runs unless it sets its own.
static SPEC: LazyLock<VerifierSpec> = LazyLock::new(|| spec(None));

/// What the in-memory engine does before it returns its outcome.
enum Engine {
    /// Return the outcome at once.
    Returns,
    /// Record the start of a step, then return the outcome.
    Progresses,
    /// Never return, holding a call whose host work ends this long after it
    /// started and is owed once the engine is dropped.
    Stalls(Duration),
    /// Record a change storage refuses, which breaks the state's writer.
    BreaksState,
}

/// One claim's host in memory.
struct MemoryHost {
    /// Where the claim's state and result are stored; every write is
    /// answered unless a test [holds](hold) it.
    recording: MemoryRecording,
    /// What reading the newest revision answers.
    newest: Result<Option<(i64, Value)>, StateError>,
    /// How the engine behaves.
    engine: Engine,
    /// What the engine returns.
    outcome: Mutex<Option<EngineOutcome>>,
    /// The approval step with an accepted decision, or a failed read.
    decided: Result<Option<TaskId>, ReadFailure>,
    /// Recovery reads made.
    reads: AtomicUsize,
    /// The state each engine run started from.
    runs: Mutex<Vec<ExecutionState>>,
    /// Whether the engine was told to defer unlanded traces, once it ran.
    defers_traces: Mutex<Option<bool>>,
    /// Whether a selected outcome encodes.
    encodes: bool,
    /// Cancelled while a selected outcome is being encoded.
    loses: Option<CancellationToken>,
}

impl MemoryHost {
    /// A host whose engine returns `outcome`, holding no revision and no
    /// decision.
    fn new(outcome: EngineOutcome) -> Self {
        let recording = MemoryRecording::default();
        for release in [&recording.checkpoints.release, &recording.results.release] {
            release.add_permits(Semaphore::MAX_PERMITS);
        }
        Self {
            recording,
            newest: Ok(None),
            engine: Engine::Returns,
            outcome: Mutex::new(Some(outcome)),
            decided: Ok(None),
            reads: AtomicUsize::new(0),
            runs: Mutex::default(),
            defers_traces: Mutex::default(),
            encodes: true,
            loses: None,
        }
    }

    /// A host that must not run its engine, answering `newest`.
    fn idle(newest: Result<Option<(i64, Value)>, StateError>) -> Self {
        Self {
            newest,
            ..Self::new(EngineOutcome::Completed(passed().into()))
        }
    }

    /// The states the engine ran from.
    ///
    /// # Panics
    /// Panics when the record is poisoned.
    fn runs(&self) -> Vec<ExecutionState> {
        self.runs.lock().expect("runs").clone()
    }

    /// Assert the engine never ran and no revision reached storage.
    ///
    /// # Panics
    /// Panics when either happened.
    fn assert_untouched(&self, case: &str) {
        assert!(self.runs().is_empty(), "{case}: the engine ran");
        assert!(
            self.recording.checkpoints.offered().is_empty(),
            "{case}: a revision was written"
        );
    }
}

impl ClaimHost for MemoryHost {
    type Target = ();
    type Recording = MemoryRecording;
    type Queue = MemoryQueue;

    /// The shared in-memory storage.
    fn recording(&self) -> MemoryRecording {
        self.recording.clone()
    }

    /// The configured answer, counted.
    ///
    /// # Errors
    /// Returns the configured [`StateError`].
    fn stored_state(
        &self,
        _system: PrincipalId,
    ) -> impl Future<Output = Result<Option<(i64, Value)>, StateError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        std::future::ready(self.newest.clone())
    }

    /// Behave as configured, then return the outcome.
    ///
    /// # Panics
    /// Panics on a second run, or when the state accepts no change.
    async fn execute(
        &self,
        _target: &(),
        _system: PrincipalId,
        state: &Arc<RunState<MemoryRecording>>,
        work: &HostWork,
        defer_unlanded_traces: bool,
    ) -> EngineOutcome {
        *self.defers_traces.lock().expect("policy") = Some(defer_unlanded_traces);
        self.runs.lock().expect("runs").push(state.snapshot());
        match self.engine {
            Engine::Returns => {}
            Engine::Progresses => state
                .begin(&Producer::plain(&task("extract"), 1))
                .expect("the change is recorded in memory"),
            Engine::Stalls(owed) => {
                let call = ToolCallsOwner::default().adopted_by(work);
                call.handle().defer(Box::pin(tokio::time::sleep(owed)));
                std::future::pending::<()>().await;
            }
            Engine::BreaksState => {
                self.recording
                    .checkpoints
                    .refuse
                    .store(true, Ordering::SeqCst);
                state
                    .begin(&Producer::plain(&task("extract"), 1))
                    .expect("the change is recorded in memory");
                assert!(state.persisted().await.is_err(), "storage refuses it");
            }
        }
        self.outcome
            .lock()
            .expect("outcome")
            .take()
            .expect("one engine run")
    }

    /// A receipt for each recorded occurrence of the decided step.
    ///
    /// # Errors
    /// Returns the configured [`ReadFailure`].
    fn decisions(
        &self,
        _system: PrincipalId,
        recorded: &[RecordedApproval],
    ) -> impl Future<Output = Result<Decisions, ReadFailure>> {
        std::future::ready(self.decided.clone().map(|decided| {
            recorded
                .iter()
                .filter(|recorded| Some(&recorded.occurrence.step) == decided.as_ref())
                .map(|recorded| {
                    let occurrence = &recorded.occurrence;
                    (
                        (
                            occurrence.step.clone(),
                            occurrence.item,
                            occurrence.iteration,
                        ),
                        receipt(recorded.approval_id),
                    )
                })
                .collect()
        }))
    }

    /// The selection itself, completing by its result identity, after losing
    /// the configured lease.
    fn result(
        &self,
        selected: &TerminalSelection,
        _attribution: Attribution,
    ) -> Option<(VerificationResultId, TerminalSelection)> {
        if let Some(lost) = &self.loses {
            lost.cancel();
        }
        self.encodes.then(|| (selected.result_id, selected.clone()))
    }
}

/// An approved receipt of `approval_id`.
fn receipt(approval_id: ApprovalId) -> ApprovalReceipt {
    ApprovalReceipt {
        approval_id,
        status: ApprovalStatus::Approved,
        actor_id: None,
        decided_at: None,
        reason: None,
    }
}

/// A step's task ID.
///
/// # Panics
/// Panics when `name` is not a task ID.
fn task(name: &str) -> TaskId {
    TaskId::new(name).expect("task id")
}

/// An input slot.
///
/// # Panics
/// Panics when `name` is not a slot name.
fn slot(name: &str) -> SlotName {
    SlotName::new(name).expect("slot name")
}

/// The undecided occurrence of approval `step`.
///
/// # Panics
/// Panics when `step` is not a task ID.
fn occurrence(step: &str) -> ApprovalOccurrence {
    ApprovalOccurrence {
        step: task(step),
        item: None,
        iteration: None,
        message: "Ship?".to_owned(),
    }
}

/// A passed outcome with no step.
fn passed() -> ExecutedOutcome {
    ExecutedOutcome {
        verdict: VerificationVerdict::Passed,
        requirements: Vec::new(),
        steps: Vec::new(),
        evidence: BTreeMap::new(),
    }
}

/// A Verifier over the one JSON input `answer`, limited to `timeout` seconds.
///
/// # Panics
/// Panics when the static spec does not decode.
fn spec(timeout: Option<u32>) -> VerifierSpec {
    let mut spec = json!({
        "inputs": { "answer": { "type": "json" } },
        "requirements": [{
            "id": "answer-is-one",
            "statement": "The answer is one.",
            "check": { "kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1 }
        }]
    });
    if let Some(seconds) = timeout {
        spec["limits"] = json!({ "timeout_seconds": seconds });
    }
    serde_json::from_value(spec).expect("Verifier spec")
}

/// The exact identity [`ROW`] records.
///
/// # Panics
/// Panics when [`ROW`] cannot be built.
fn identity() -> ExecutionIdentity {
    ROW.identity.clone()
}

/// The exact Verifier and subject of [`identity`].
///
/// # Panics
/// Panics when [`ROW`] cannot be built.
fn cards() -> (CardRef, CardRef) {
    let identity = identity();
    (identity.verifier, identity.subject)
}

/// A first claim of a first attempt of three, with a minute left, whose
/// target can run.
///
/// # Panics
/// Panics when [`ROW`] or [`SPEC`] cannot be built.
fn first_claim() -> Claim<'static, ()> {
    let row = &*ROW;
    let abandon = CancellationToken::new();
    Claim {
        facts: ClaimFacts {
            tenant: DataTenantId::new_v7(),
            execution_id: row.execution_id,
            verifier_uid: &row.verifier_uid,
            card_uid: &row.card_uid,
            owner_card_uid: None,
            run_id: None,
            group_id: None,
            deployment_environment: None,
            subject: row.attribution.sub_principal_id,
            attempt: 1,
            max_attempts: 3,
            exhausted: false,
            claimed_before: false,
            claimed_at: Instant::now(),
            age: Duration::ZERO,
            remaining: Duration::from_mins(1),
        },
        system: Some(row.attribution.act_principal_id),
        target: ClaimTarget::Ready {
            target: &(),
            spec: &SPEC,
            verifier: &row.identity.verifier,
            subject: &row.identity.subject,
        },
        lost: abandon.child_token(),
        stop: CancellationToken::new(),
        abandon,
    }
}

/// [`first_claim`] of an execution an earlier claim leased.
///
/// # Panics
/// As [`first_claim`].
fn reclaim() -> Claim<'static, ()> {
    let mut claim = first_claim();
    claim.facts.claimed_before = true;
    claim
}

/// A target refused with the code `verifier_unavailable`.
fn refused(cards: Option<(CardRef, CardRef)>) -> ClaimTarget<'static, ()> {
    ClaimTarget::Refused {
        error: failure("verifier_unavailable", "the Verifier Card cannot be loaded"),
        cards,
    }
}

/// `state` as storage holds it at revision 1.
///
/// # Panics
/// Panics when it does not encode.
fn stored(state: &ExecutionState) -> (i64, Value) {
    let value = vala_verify_history::encode(state).expect("the state encodes");
    (1, value)
}

/// The state and ending of a claim that held its state.
///
/// # Panics
/// Panics when `end` held none.
fn held(end: ClaimEnd<MemoryRecording>) -> (RunState<MemoryRecording>, Ending) {
    match end {
        ClaimEnd::Held(state, ending) => (state, ending),
        ClaimEnd::Unrecorded(error) => panic!("unrecorded: {error:?}"),
        ClaimEnd::Unrecovered(requeue) => panic!("unrecovered: {requeue:?}"),
    }
}

/// The recorded failure `ending` decided.
///
/// # Panics
/// Panics when it decided anything else.
fn failed(ending: Ending) -> TerminalFailure {
    match ending {
        Ending::Decided(Decision::Failed(failure)) => failure,
        ending => panic!("not a failure: {ending:?}"),
    }
}

/// Proves only a reclaim reads state: a first claim starts fresh without the
/// read, even one that would fail, a reclaim's engine starts from exactly
/// the stored progress, and a reclaim nothing was stored for starts fresh.
///
/// # Panics
/// Panics when a first claim reads, or an engine starts from other state.
#[tokio::test]
async fn only_a_reclaim_reads_the_state_it_restores() {
    let unread = MemoryHost {
        newest: Err(StateError::Unavailable("down".to_owned())),
        ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
    };
    let (_, ending) = held(first_claim().decide(&unread, &HostWork::default()).await);
    assert!(matches!(ending, Ending::Decided(Decision::Selected(_))));
    assert_eq!(unread.reads.load(Ordering::SeqCst), 0);
    assert!(unread.runs()[0].invocations.is_empty());

    let mut progress = ExecutionState::fresh();
    progress.waiting = BTreeSet::from([slot("ci")]);
    progress.identity = Some(identity());
    for (newest, expected) in [
        (Ok(Some(stored(&progress))), progress.waiting.clone()),
        (Ok(None), BTreeSet::new()),
    ] {
        let host = MemoryHost {
            newest,
            ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
        };
        held(reclaim().decide(&host, &HostWork::default()).await);
        assert_eq!(host.reads.load(Ordering::SeqCst), 1);
        assert_eq!(host.runs()[0].waiting, expected);
    }
}

/// Proves state that cannot be recovered never starts fresh: a paused host,
/// a failed read and an unknown format each defer with their own reason,
/// for a runnable, a refused and an exhausted claim, with no engine run and
/// no write.
///
/// # Panics
/// Panics when a claim ends otherwise, runs, or writes.
#[tokio::test]
async fn an_unrecoverable_state_defers_with_its_reason() {
    for (newest, code) in [
        (Err(StateError::Busy), RUNTIME_BUSY),
        (
            Err(StateError::Unavailable("down".to_owned())),
            STATE_UNAVAILABLE,
        ),
        (Ok(Some((1, json!({ "format": 999 })))), STATE_INCOMPATIBLE),
    ] {
        let mut refusal = reclaim();
        refusal.target = refused(Some(cards()));
        let mut exhausted = reclaim();
        exhausted.facts.exhausted = true;
        for (claim, case) in [
            (reclaim(), "runnable"),
            (refusal, "refused"),
            (exhausted, "exhausted"),
        ] {
            let host = MemoryHost::idle(newest.clone());
            let ClaimEnd::Unrecovered(Requeue::Defer(error)) =
                claim.decide(&host, &HostWork::default()).await
            else {
                panic!("{case} {code}: the claim did not defer");
            };
            assert_eq!(error.code, code, "{case}");
            host.assert_untouched(case);
        }
    }
}

/// Proves a verdict whose state no longer accepts changes is not decided:
/// the claim retries, even on its final attempt.
///
/// # Panics
/// Panics when the claim decides or ends for another reason.
#[tokio::test]
async fn a_stale_change_retries_the_claim() {
    let mut claim = first_claim();
    claim.facts.attempt = claim.facts.max_attempts;
    let host = MemoryHost {
        engine: Engine::BreaksState,
        ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
    };
    let (state, ending) = held(claim.decide(&host, &HostWork::default()).await);
    let Ending::Undecided(Requeue::Retry(error)) = ending else {
        panic!("the claim did not retry: {ending:?}");
    };
    assert_eq!(error.code, EXECUTION_INTERRUPTED);
    assert_eq!(state.decision(), None);
}

/// Proves the order of a claim that computes nothing: a refused target ends
/// with its own error even once exhausted, an exhausted claim errors and an
/// expired one times out, and each instead answers the decision its state
/// already recorded, writing nothing more.
///
/// # Panics
/// Panics when the engine runs, a recorded decision is replaced, or an
/// undecided claim ends for another reason.
#[tokio::test]
async fn a_recorded_decision_precedes_refusal_exhaustion_and_expiry() {
    let recorded = TerminalFailure {
        status: VerificationExecutionStatus::Cancelled,
        error: failure("recorded", "recorded"),
        ended_at: Utc::now(),
    };
    let mut decided = ExecutionState::fresh();
    decided.failure = Some(recorded.clone());
    let errored = VerificationExecutionStatus::Errored;
    for (refuse, exhausted, expired, status, code) in [
        (true, false, false, errored, "verifier_unavailable"),
        (true, true, true, errored, "verifier_unavailable"),
        (false, true, true, errored, LEASE_EXPIRED),
        (
            false,
            false,
            true,
            VerificationExecutionStatus::TimedOut,
            EXECUTION_TIMED_OUT,
        ),
    ] {
        let claim = || {
            let mut claim = reclaim();
            claim.facts.exhausted = exhausted;
            if expired {
                claim.facts.remaining = Duration::ZERO;
            }
            if refuse {
                claim.target = refused(Some(cards()));
            }
            claim
        };
        let host = MemoryHost::idle(Ok(Some(stored(&decided))));
        let (_, ending) = held(claim().decide(&host, &HostWork::default()).await);
        assert_eq!(failed(ending), recorded, "{code}");
        host.assert_untouched(code);

        let host = MemoryHost::idle(Ok(None));
        let (state, ending) = held(claim().decide(&host, &HostWork::default()).await);
        let failure = failed(ending);
        assert_eq!(
            (failure.status, failure.error.code.as_str()),
            (status, code)
        );
        let state = state.snapshot();
        assert_eq!(state.failure, Some(failure), "{code}");
        assert_eq!(state.identity, Some(identity()), "{code}");
        assert!(host.runs().is_empty(), "{code}: the engine ran");
    }
}

/// Proves nothing is recorded without someone to record it as: a missing
/// SYSTEM principal errors without a read, keeping a refused target's own
/// error, and a refused target without a readable identity errors unless its
/// state already holds one.
///
/// # Panics
/// Panics when a claim substitutes an identity, writes state, or runs.
#[tokio::test]
async fn a_missing_principal_or_identity_errors_unrecorded() {
    let unprincipled = |target| Claim {
        system: None,
        target,
        ..reclaim()
    };
    for (claim, code, reads) in [
        (unprincipled(reclaim().target), SYSTEM_PRINCIPAL_MISSING, 0),
        (
            unprincipled(refused(Some(cards()))),
            "verifier_unavailable",
            0,
        ),
        (
            Claim {
                target: refused(None),
                ..reclaim()
            },
            "verifier_unavailable",
            1,
        ),
    ] {
        let host = MemoryHost::idle(Ok(None));
        let ClaimEnd::Unrecorded(error) = claim.decide(&host, &HostWork::default()).await else {
            panic!("{code}: the claim held a state");
        };
        assert_eq!(error.code, code);
        assert_eq!(host.reads.load(Ordering::SeqCst), reads, "{code}");
        host.assert_untouched(code);
    }

    let mut identified = ExecutionState::fresh();
    identified.identity = Some(identity());
    let host = MemoryHost::idle(Ok(Some(stored(&identified))));
    let claim = Claim {
        target: refused(None),
        ..reclaim()
    };
    let (state, ending) = held(claim.decide(&host, &HostWork::default()).await);
    assert_eq!(failed(ending).error.code, "verifier_unavailable");
    assert_eq!(state.snapshot().identity, identified.identity);
}

/// Proves the deadline is the original one: time spent before the claim is
/// decided counts, the Verifier's own limit counts from admission, and the
/// sooner of both ends a stalled engine, but only once the host work it
/// started has ended.
///
/// # Panics
/// Panics when the claim ends earlier or later, or other than timed out.
#[tokio::test(start_paused = true)]
async fn the_original_deadline_ends_a_stalled_engine() {
    let seconds = Duration::from_secs;
    for (authored, owed, expected) in [
        // 10 s remained at the claim and loading spent 2.
        (None, seconds(0), seconds(8)),
        // 9 s authored, 4 of them spent before the claim and 2 loading.
        (Some(9), seconds(0), seconds(3)),
        // The Verifier's limit never extends what remained.
        (Some(60), seconds(0), seconds(8)),
        (Some(9), seconds(5), seconds(5)),
    ] {
        let authored_spec = spec(authored);
        let mut claim = reclaim();
        claim.facts.remaining = seconds(10);
        claim.facts.age = seconds(4);
        claim.target = ClaimTarget::Ready {
            target: &(),
            spec: &authored_spec,
            verifier: &ROW.identity.verifier,
            subject: &ROW.identity.subject,
        };
        tokio::time::advance(seconds(2)).await;
        let host = MemoryHost {
            engine: Engine::Stalls(owed),
            ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
        };
        let started = Instant::now();
        let (_, ending) = held(claim.decide(&host, &HostWork::default()).await);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= expected && elapsed < expected + Duration::from_millis(10),
            "{authored:?} {owed:?}: ended after {elapsed:?}"
        );
        let failure = failed(ending);
        assert_eq!(failure.status, VerificationExecutionStatus::TimedOut);
        assert_eq!(failure.error.code, EXECUTION_TIMED_OUT);
    }
}

/// Proves the attempt limit: one retryable failure retries below the limit
/// and terminates with its own reason at it, while a capacity refusal defers
/// at either. The engine is told to defer unlanded traces by the same limit.
///
/// # Panics
/// Panics when the failure ends otherwise or loses its reason, or the engine
/// is told otherwise.
#[tokio::test]
async fn a_retryable_failure_terminates_only_at_the_attempt_limit() {
    let execution = ExecutionId::new_v7();
    let error = failure(
        EXECUTION_INTERRUPTED,
        "a verification block task stopped unexpectedly",
    );
    for attempt in [2, 3] {
        let decide = async |cause| {
            let mut claim = first_claim();
            claim.facts.attempt = attempt;
            let host = MemoryHost::new(EngineOutcome::classify(execution, cause));
            let (_, ending) = held(claim.decide(&host, &HostWork::default()).await);
            assert_eq!(
                *host.defers_traces.lock().expect("policy"),
                Some(attempt == 2),
                "attempt {attempt}"
            );
            ending
        };
        let ending = decide(EngineError::Join("panicked".to_owned())).await;
        if attempt == 2 {
            assert_eq!(ending, Ending::Undecided(Requeue::Retry(error.clone())));
        } else {
            let failure = failed(ending);
            assert_eq!(failure.status, VerificationExecutionStatus::Errored);
            assert_eq!(failure.error, error);
        }
        let ending = decide(EngineError::Busy("full".to_owned())).await;
        assert!(
            matches!(&ending, Ending::Undecided(Requeue::Defer(error)) if error.code == RUNTIME_BUSY),
            "attempt {attempt}: {ending:?}"
        );
    }
}

/// Proves every engine failure keeps its kind and reason: only transient
/// ones retry, a wait keeps exactly what it waits for, and invalid input and
/// a missing definition name their cause.
///
/// # Panics
/// Panics when a failure is classified otherwise.
#[test]
fn each_engine_failure_keeps_its_kind_and_reason() {
    use VerificationExecutionStatus::{Errored, TimedOut};
    let classify = |error| EngineOutcome::classify(ExecutionId::new_v7(), error);
    let reason = || "the slot is undeclared".to_owned();
    for (error, status, code) in [
        (EngineError::DeadlineExceeded, TimedOut, EXECUTION_TIMED_OUT),
        (
            EngineError::Plan(wyrd_spec::error::WyrdError::internal("cycle")),
            Errored,
            VERIFIER_INVALID,
        ),
        (
            EngineError::Capture(ExecError::ContextHashFailed { reason: reason() }),
            Errored,
            RESULT_INVALID,
        ),
        (
            EngineError::DefinitionUnavailable(reason()),
            Errored,
            CAPABILITY_UNAVAILABLE,
        ),
        (EngineError::InputInvalid(reason()), Errored, INPUT_INVALID),
        (EngineError::InputTooLarge(reason()), Errored, INPUT_INVALID),
    ] {
        let EngineOutcome::Terminal(found, failure) = classify(error) else {
            panic!("{code}: not terminal");
        };
        assert_eq!((found, failure.code.as_str()), (status, code));
        if [CAPABILITY_UNAVAILABLE, INPUT_INVALID].contains(&code) {
            assert_eq!(failure.message, reason());
        }
    }
    for (error, code) in [
        (EngineError::Checkpoint(reason()), EXECUTION_INTERRUPTED),
        (
            EngineError::EvidenceUnavailable(reason()),
            EVIDENCE_UNAVAILABLE,
        ),
    ] {
        let outcome = classify(error);
        assert!(
            matches!(&outcome, EngineOutcome::Retry(error) if error.code == code),
            "{outcome:?}"
        );
    }
    let (inputs, approvals) = (BTreeSet::from([slot("ci")]), vec![occurrence("sign-off")]);
    assert_eq!(
        classify(EngineError::Waiting {
            inputs: inputs.clone(),
            approvals: approvals.clone(),
        }),
        EngineOutcome::Parked(inputs, approvals)
    );
}

/// Proves an unpublished input record waits for free only while it may
/// still publish, and that a failed read of it always spends an attempt
/// while unreadable evidence, decisions and selected sources and memory
/// pressure never do.
///
/// # Panics
/// Panics when a read failure ends otherwise.
#[test]
fn an_unpublished_input_defers_only_within_its_bound() {
    let within = PUBLICATION_BOUND.saturating_sub(Duration::from_millis(1));
    for (read, retries) in [
        (ReadFailure::InputUnpublished { age: within }, false),
        (
            ReadFailure::InputUnpublished {
                age: PUBLICATION_BOUND,
            },
            true,
        ),
        (ReadFailure::InputUnreadable, true),
        (ReadFailure::EvidenceUnreadable, false),
        (ReadFailure::ApprovalsUnreadable, false),
        (ReadFailure::SourcesUnreadable, false),
        (ReadFailure::Busy, false),
    ] {
        let code = if read == ReadFailure::Busy {
            RUNTIME_BUSY
        } else {
            EVIDENCE_UNAVAILABLE
        };
        let (retried, error) = match read.into() {
            EngineOutcome::Retry(error) => (true, error),
            EngineOutcome::Deferred(error) => (false, error),
            outcome => panic!("{read:?}: {outcome:?}"),
        };
        assert_eq!((retried, error.code.as_str()), (retries, code), "{read:?}");
    }
}

/// Proves a park records what it waits for and rechecks no later than a
/// minute or its deadline, and that a decision accepted for a parked
/// occurrence while the engine still ran continues it at once. A decision
/// of another occurrence, or one that cannot be read, does not.
///
/// # Panics
/// Panics when the park loses a wait or rechecks at another time.
#[tokio::test(start_paused = true)]
async fn a_park_continues_at_once_only_for_its_own_decision() {
    for (decided, remaining, recheck) in [
        (Ok(None), Duration::from_mins(5), PARK_RECHECK),
        (Ok(None), Duration::from_secs(20), Duration::from_secs(20)),
        (
            Ok(Some(task("sign-off"))),
            Duration::from_mins(5),
            Duration::ZERO,
        ),
        (
            Ok(Some(task("earlier"))),
            Duration::from_mins(5),
            PARK_RECHECK,
        ),
        (
            Err(ReadFailure::ApprovalsUnreadable),
            Duration::from_mins(5),
            PARK_RECHECK,
        ),
    ] {
        let mut settled = ExecutionState::fresh();
        settled.approvals = vec![RecordedApproval {
            approval_id: crate::approval_id(ExecutionId::new_v7(), &occurrence("earlier")),
            occurrence: occurrence("earlier"),
        }];
        let mut claim = reclaim();
        claim.facts.remaining = remaining;
        let host = MemoryHost {
            newest: Ok(Some(stored(&settled))),
            decided: decided.clone(),
            ..MemoryHost::new(EngineOutcome::Parked(
                BTreeSet::from([slot("ci")]),
                vec![occurrence("sign-off")],
            ))
        };
        let (state, ending) = held(claim.decide(&host, &HostWork::default()).await);
        assert_eq!(
            ending,
            Ending::Undecided(Requeue::Park(recheck)),
            "{decided:?}"
        );
        let parked = state.snapshot();
        assert_eq!(parked.waiting, BTreeSet::from([slot("ci")]));
        assert_eq!(parked.approvals.len(), 2);
        assert_eq!(parked.approvals[1].occurrence, occurrence("sign-off"));
    }
}

/// Proves a selected outcome keeps only the evidence the engine added: the
/// input record already owns what the Verifier declares.
///
/// # Panics
/// Panics when declared evidence is kept or added evidence is lost.
#[tokio::test]
async fn a_selection_keeps_only_the_evidence_the_engine_added() {
    let declaration = || -> InputDeclaration {
        serde_json::from_value(json!({ "kind": "json", "value": 1 })).expect("declaration")
    };
    let mut outcome = passed();
    outcome.evidence = BTreeMap::from([
        (slot("answer"), declaration()),
        (slot("fetched"), declaration()),
    ]);
    let host = MemoryHost::new(EngineOutcome::Completed(outcome.into()));
    let (_, ending) = held(first_claim().decide(&host, &HostWork::default()).await);
    let Ending::Decided(Decision::Selected(selected)) = ending else {
        panic!("no outcome was selected: {ending:?}");
    };
    let kept: Vec<_> = selected.outcome.evidence.keys().cloned().collect();
    assert_eq!(kept, [slot("fetched")]);
}

/// Hold every write `release` answers until a test adds permits.
fn hold(release: &Semaphore) {
    release.forget_permits(Semaphore::MAX_PERMITS);
}

/// Drive `run` until `arrived` is notified, then prove it stays pending.
///
/// # Panics
/// Panics when `run` settles, or nothing arrives within ten seconds.
async fn held_at<F: Future + Unpin>(run: &mut F, arrived: &Notify, case: &str) {
    tokio::select! {
        biased;
        _ = &mut *run => panic!("{case}: the claim settled before its record was accepted"),
        () = arrived.notified() => {}
        () = tokio::time::sleep(Duration::from_secs(10)) => panic!("{case}: no record arrived"),
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(20), run)
            .await
            .is_err(),
        "{case}: the claim waits for the held record"
    );
}

/// Run `claim` to its settlement of `lease`.
///
/// # Panics
/// Panics when the queue never commits it.
async fn settled(claim: Claim<'_, ()>, host: &MemoryHost, lease: &mut MemoryLease) -> Settled {
    claim.run(host, lease).await.expect("the claim settles")
}

/// The code of the one error `queue` was last settled with.
///
/// # Panics
/// Panics when the last settlement carries no error.
fn settled_code(queue: &MemoryQueue) -> String {
    match queue.settled().pop() {
        Some(
            ClaimSettlement::Terminate(_, error)
            | ClaimSettlement::Requeue(Requeue::Retry(error) | Requeue::Defer(error)),
        ) => error.code,
        settlement => panic!("settled without an error: {settlement:?}"),
    }
}

/// Proves nothing a claim ends in outruns its state: while storage holds the
/// revision they depend on, a retry, a deferral, a park, a failure and a
/// selected outcome each neither settle nor record a result, and each then
/// commits as decided.
///
/// # Panics
/// Panics when an ending settles early or as anything else.
#[tokio::test]
async fn no_ending_outruns_the_required_revision() {
    let error = || failure("engine", "engine");
    for (outcome, expected) in [
        (EngineOutcome::Retry(error()), Settled::Retrying),
        (EngineOutcome::Deferred(error()), Settled::Deferred),
        (
            EngineOutcome::Parked(BTreeSet::from([slot("ci")]), Vec::new()),
            Settled::Parked,
        ),
        (
            EngineOutcome::Terminal(VerificationExecutionStatus::Cancelled, error()),
            Settled::Terminated(VerificationExecutionStatus::Cancelled),
        ),
        (
            EngineOutcome::Completed(passed().into()),
            Settled::Completed,
        ),
    ] {
        let case = expected.label();
        let host = MemoryHost {
            engine: Engine::Progresses,
            ..MemoryHost::new(outcome)
        };
        let MemoryRecording {
            checkpoints,
            results,
            ..
        } = &host.recording;
        hold(&checkpoints.release);
        let queue = MemoryQueue::holding("held");
        let mut lease = queue.claim();
        let mut run = Box::pin(settled(first_claim(), &host, &mut lease));
        held_at(&mut run, &checkpoints.arrived, case).await;
        assert_eq!(queue.offers(), 0, "{case}: settled early");
        assert!(results.offered().is_empty(), "{case}: delivered early");
        checkpoints.release.add_permits(Semaphore::MAX_PERMITS);
        assert_eq!(run.await, expected);
        let (_, state) = vala_verify_history::restore(checkpoints.accepted().pop())
            .expect("the revision restores");
        assert_eq!(state.invocations.len(), 1, "{case}: progress was lost");
        assert_eq!(queue.settled().len(), 1, "{case}");
        assert_eq!(
            results.accepted().len(),
            usize::from(expected == Settled::Completed),
            "{case}"
        );
    }
}

/// Proves a claim whose revision is refused, or whose lease is lost while it
/// is held, never ends as decided: refusal retries, and a lost lease offers
/// the queue nothing.
///
/// # Panics
/// Panics when an unaccepted revision settles as the park it was for.
#[tokio::test]
async fn an_unaccepted_revision_never_settles_as_decided() {
    for refused in [true, false] {
        let host = MemoryHost {
            engine: Engine::Progresses,
            ..MemoryHost::new(EngineOutcome::Parked(
                BTreeSet::from([slot("ci")]),
                Vec::new(),
            ))
        };
        let checkpoints = &host.recording.checkpoints;
        hold(&checkpoints.release);
        let queue = MemoryQueue::holding("held");
        let mut lease = queue.claim();
        let claim = first_claim();
        let lost = claim.lost.clone();
        let mut run = Box::pin(settled(claim, &host, &mut lease));
        held_at(&mut run, &checkpoints.arrived, "park").await;
        if refused {
            checkpoints.refuse.store(true, Ordering::SeqCst);
            checkpoints.release.add_permits(1);
            assert_eq!(run.await, Settled::Retrying);
            assert_eq!(settled_code(&queue), EXECUTION_INTERRUPTED);
        } else {
            lost.cancel();
            assert_eq!(run.await, Settled::Stale);
            assert_eq!(queue.offers(), 0);
        }
    }
}

/// Proves an outcome completes only on its own receipt and is selected once:
/// the claim waits while its result is held and retries when it is refused,
/// and the next claim delivers the identity, times and detail the state
/// recorded without running the engine, even when its target is refused or
/// its attempts and deadline are spent.
///
/// # Panics
/// Panics when a claim completes without a receipt, runs again, or delivers
/// another selection.
#[tokio::test]
async fn a_selection_completes_only_once_its_result_is_durable() {
    for case in ["runnable", "refused", "exhausted"] {
        let queue = MemoryQueue::holding("selected");
        let host = MemoryHost::new(EngineOutcome::Completed(passed().into()));
        let MemoryRecording {
            checkpoints,
            results,
            ..
        } = &host.recording;
        hold(&results.release);
        let mut lease = queue.claim();
        let mut run = Box::pin(settled(first_claim(), &host, &mut lease));
        held_at(&mut run, &results.arrived, case).await;
        assert_eq!(queue.offers(), 0, "{case}: settled without a receipt");
        results.refuse.store(true, Ordering::SeqCst);
        results.release.add_permits(1);
        assert_eq!(run.await, Settled::Retrying, "{case}");
        assert_eq!(settled_code(&queue), RESULT_UNDELIVERED);
        let selected = results.offered();

        let mut claim = reclaim();
        match case {
            "refused" => claim.target = refused(Some(cards())),
            "exhausted" => {
                claim.facts.exhausted = true;
                claim.facts.remaining = Duration::ZERO;
            }
            _ => {}
        }
        let host = MemoryHost::idle(Ok(checkpoints.accepted().pop()));
        let end = settled(claim, &host, &mut queue.claim()).await;
        assert_eq!(end, Settled::Completed, "{case}");
        assert_eq!(host.recording.results.accepted(), selected, "{case}");
        assert_eq!(
            queue.settled().pop(),
            Some(ClaimSettlement::Complete(selected[0].result_id)),
            "{case}"
        );
        host.assert_untouched(case);
    }
}

/// Proves the lease fences settlement: a claim another one superseded while
/// its result was in flight changes nothing, and the holder completes the
/// execution once with the same result.
///
/// # Panics
/// Panics when the superseded claim commits or the holder cannot.
#[tokio::test]
async fn a_superseded_claim_settles_nothing() {
    let queue = MemoryQueue::holding("reclaimed");
    let host = MemoryHost::new(EngineOutcome::Completed(passed().into()));
    let results = &host.recording.results;
    hold(&results.release);
    let mut first = queue.claim();
    let mut run = Box::pin(settled(first_claim(), &host, &mut first));
    held_at(&mut run, &results.arrived, "first").await;
    queue.expire();
    let mut second = queue.claim();
    results.release.add_permits(1);
    assert_eq!(run.await, Settled::Stale);
    assert_eq!(queue.settled(), []);

    let next = MemoryHost::idle(Ok(host.recording.checkpoints.accepted().pop()));
    assert_eq!(
        settled(reclaim(), &next, &mut second).await,
        Settled::Completed
    );
    assert_eq!(
        queue.settled(),
        [ClaimSettlement::Complete(results.accepted()[0].result_id)]
    );
    assert_eq!(next.recording.results.accepted(), results.accepted());
}

/// Proves a lease lost while the result is built is seen before delivery:
/// nothing is handed to the recording and the queue is offered nothing,
/// whether or not the result encodes.
///
/// # Panics
/// Panics when a result or a settlement is offered.
#[tokio::test]
async fn a_lease_lost_while_building_the_result_delivers_nothing() {
    for encodes in [true, false] {
        let queue = MemoryQueue::holding("building");
        let claim = first_claim();
        let host = MemoryHost {
            encodes,
            loses: Some(claim.lost.clone()),
            ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
        };
        let end = settled(claim, &host, &mut queue.claim()).await;
        assert_eq!(end, Settled::Stale, "encodes: {encodes}");
        assert!(host.recording.results.offered().is_empty());
        assert_eq!(queue.offers(), 0, "encodes: {encodes}");
    }
}

/// Proves an interrupted claim outlives the host work its engine started: a
/// lost lease returns, and an abandoned claim releases its execution, only
/// once that work has ended, and neither before.
///
/// # Panics
/// Panics when the claim returns or offers a settlement while the work runs,
/// or ends otherwise.
#[tokio::test(start_paused = true)]
async fn an_interrupted_claim_waits_for_its_started_host_work() {
    let seconds = Duration::from_secs;
    for (abandoned, expected, offers) in [(false, Settled::Stale, 0), (true, Settled::Released, 1)]
    {
        let queue = MemoryQueue::holding("interrupted");
        let host = MemoryHost {
            engine: Engine::Stalls(seconds(5)),
            ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
        };
        let claim = first_claim();
        let interrupt = if abandoned {
            &claim.abandon
        } else {
            &claim.lost
        }
        .clone();
        let mut lease = queue.claim();
        let started = Instant::now();
        let (end, ()) = tokio::join!(settled(claim, &host, &mut lease), async {
            tokio::time::sleep(seconds(1)).await;
            interrupt.cancel();
            tokio::time::sleep(seconds(3)).await;
            assert_eq!(queue.offers(), 0, "{expected:?}: offered during the drain");
        });
        assert_eq!(end, expected);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= seconds(5) && elapsed < seconds(6),
            "{expected:?}: ended after {elapsed:?}"
        );
        assert_eq!(queue.offers(), offers, "{expected:?}");
        assert!(host.recording.results.offered().is_empty(), "{expected:?}");
    }
}

/// Proves a settlement that cannot commit is offered again with doubling
/// waits, delivering its result once, until the queue commits it or the
/// lease is lost.
///
/// # Panics
/// Panics when the claim gives up early, delivers again, or outlives its
/// lease.
#[tokio::test(start_paused = true)]
async fn a_failed_settlement_is_offered_again_while_the_lease_holds() {
    let queue = MemoryQueue::holding("unavailable");
    queue.fail_next(3);
    let host = MemoryHost::new(EngineOutcome::Completed(passed().into()));
    let started = Instant::now();
    let end = settled(first_claim(), &host, &mut queue.claim()).await;
    assert_eq!(end, Settled::Completed);
    let waited = started.elapsed();
    assert!(
        waited >= SETTLE_INITIAL * 7 && waited < SETTLE_INITIAL * 8,
        "waited {waited:?}"
    );
    assert_eq!(queue.offers(), 4);
    assert_eq!(host.recording.results.offered().len(), 1);

    let queue = MemoryQueue::holding("unavailable");
    queue.fail_next(usize::MAX);
    let host = MemoryHost::new(EngineOutcome::Completed(passed().into()));
    let (claim, mut lease) = (first_claim(), queue.claim());
    let lost = claim.lost.clone();
    let (end, ()) = tokio::join!(claim.run(&host, &mut lease), async {
        tokio::time::sleep(Duration::from_mins(1)).await;
        lost.cancel();
    });
    end.expect_err("a lost lease ends the offers");
    let offers = queue.offers();
    assert!(
        offers >= 12,
        "{offers} offers in a minute: the wait is bounded"
    );
    assert_eq!(queue.settled(), []);
}

/// Proves a stopping process charges no execution for its own shutdown: a
/// retryable failure releases while a decided outcome still commits, and an
/// abandoned claim releases what it was running.
///
/// # Panics
/// Panics when a claim commits otherwise.
#[tokio::test]
async fn a_stopping_process_releases_unfinished_claims() {
    let retry = EngineOutcome::Retry(failure("engine", "engine"));
    for (outcome, expected) in [
        (retry, Settled::Released),
        (
            EngineOutcome::Completed(passed().into()),
            Settled::Completed,
        ),
    ] {
        let queue = MemoryQueue::holding("stopping");
        let claim = first_claim();
        claim.stop.cancel();
        let end = settled(claim, &MemoryHost::new(outcome), &mut queue.claim()).await;
        assert_eq!(end, expected);
    }

    let queue = MemoryQueue::holding("abandoned");
    let host = MemoryHost {
        engine: Engine::Stalls(Duration::ZERO),
        ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
    };
    let (claim, mut lease) = (first_claim(), queue.claim());
    let abandon = claim.abandon.clone();
    let (end, ()) = tokio::join!(settled(claim, &host, &mut lease), async {
        tokio::task::yield_now().await;
        abandon.cancel();
    });
    assert_eq!(end, Settled::Released);
    assert_eq!(queue.runnable().len(), 1, "another process can claim it");
}

/// Proves an exhausted claim, with no attempt to spend or give back, keeps
/// its lease when its state cannot be read, its result is refused or its
/// process abandons it, so another claim ends it truthfully.
///
/// # Panics
/// Panics when the claim settles.
#[tokio::test]
async fn an_exhausted_claim_never_requeues() {
    let exhausted = || {
        let mut claim = reclaim();
        claim.facts.exhausted = true;
        claim
    };
    let queue = MemoryQueue::holding("exhausted");
    let mut lease = queue.claim();
    let unreadable = MemoryHost::idle(Err(StateError::Busy));
    let end = settled(exhausted(), &unreadable, &mut lease).await;
    assert_eq!(end, Settled::Stale);

    let selected = MemoryHost::new(EngineOutcome::Completed(passed().into()));
    held(first_claim().decide(&selected, &HostWork::default()).await)
        .0
        .persisted()
        .await
        .expect("the selection is accepted");
    let undelivered = MemoryHost::idle(Ok(selected.recording.checkpoints.accepted().pop()));
    let results = &undelivered.recording.results;
    results.refuse.store(true, Ordering::SeqCst);
    let end = settled(exhausted(), &undelivered, &mut lease).await;
    assert_eq!(end, Settled::Stale);
    assert_eq!(results.offered().len(), 1);

    let host = MemoryHost::idle(Ok(None));
    let checkpoints = &host.recording.checkpoints;
    hold(&checkpoints.release);
    let claim = exhausted();
    let abandon = claim.abandon.clone();
    let mut run = Box::pin(settled(claim, &host, &mut lease));
    held_at(&mut run, &checkpoints.arrived, "exhausted").await;
    abandon.cancel();
    assert_eq!(run.await, Settled::Stale);
    assert_eq!(queue.offers(), 0);
}

/// Proves a selected outcome that cannot be encoded ends the execution
/// `errored` with nothing delivered.
///
/// # Panics
/// Panics when the claim ends otherwise or delivers a result.
#[tokio::test]
async fn an_unencodable_result_errors_the_execution() {
    let queue = MemoryQueue::holding("unencodable");
    let host = MemoryHost {
        encodes: false,
        ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
    };
    let end = settled(first_claim(), &host, &mut queue.claim()).await;
    assert_eq!(
        end,
        Settled::Terminated(VerificationExecutionStatus::Errored)
    );
    assert_eq!(settled_code(&queue), RESULT_INVALID);
    assert!(host.recording.results.offered().is_empty());
}
