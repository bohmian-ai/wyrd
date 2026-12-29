//! One claim over an in-memory host: a selected history, a scripted engine
//! outcome, accepted approvals and a fenced queue, with no server.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

use serde_json::json;
use tokio::sync::{Notify, Semaphore};
use vala_verify_eval::{Checkpoints as _, ExecError, ToolCallsOwner};
use wyrd_spec::ids::{ApprovalId, VerificationResultId};
use wyrd_spec::verification::execution::{
    ApprovalReceipt, ApprovalStatus, InputDeclaration, Producer,
};
use wyrd_spec::verification::state::{ExecutionState, TerminalFailure};
use wyrd_spec::verification::{TaskId, VerificationVerdict};

use super::*;
use crate::engine::tests::{MemoryFrames, MemoryLease, MemoryQueue, MemoryRecording, MemoryWrites};
use crate::progress::tests::{Admitted, Live};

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
    /// The claimed execution, its history and its queue.
    execution: Arc<Admitted>,
    /// The claim's access to its row.
    lease: MemoryLease,
    /// Why the selected history cannot be read, if it cannot.
    unreadable: Option<StateError>,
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
}

impl MemoryHost {
    /// The first claim of a new execution over storage that answers every
    /// write, whose engine returns `outcome`.
    fn new(outcome: EngineOutcome) -> Self {
        Self::claiming(Arc::new(Admitted::new()), outcome)
    }

    /// As [`Self::new`], over storage that holds every write.
    fn held(outcome: EngineOutcome) -> Self {
        Self::claiming(Arc::new(Admitted::held()), outcome)
    }

    /// A claim of `execution`, whose engine returns `outcome`, before any
    /// decision.
    ///
    /// # Panics
    /// Panics when the execution is not runnable.
    fn claiming(execution: Arc<Admitted>, outcome: EngineOutcome) -> Self {
        Self {
            lease: execution.queue.claim(),
            execution,
            unreadable: None,
            engine: Engine::Returns,
            outcome: Mutex::new(Some(outcome)),
            decided: Ok(None),
            reads: AtomicUsize::new(0),
            runs: Mutex::default(),
            defers_traces: Mutex::default(),
        }
    }

    /// The claim that takes over an execution whose last claim made `change`
    /// and died, and whose engine returns `outcome`.
    ///
    /// # Panics
    /// Panics when the change is not selected.
    async fn after(change: impl FnOnce(&Live), outcome: EngineOutcome) -> Self {
        let execution = Admitted::new();
        let (state, _lease) = execution.claim();
        change(&state);
        state.persisted().await.expect("the change is selected");
        drop(state);
        execution.queue.expire();
        Self::claiming(Arc::new(execution), outcome)
    }

    /// This claim on its first attempt of three, with a minute left and a
    /// target that can run.
    fn claim(&self) -> Claim<'_, ()> {
        let identity = &self.execution.identity;
        let abandon = CancellationToken::new();
        Claim {
            facts: ClaimFacts {
                execution_id: self.execution.key.execution,
                attempt: 1,
                max_attempts: 3,
                exhausted: false,
                claimed_at: Instant::now(),
                age: Duration::ZERO,
                remaining: Duration::from_mins(1),
            },
            system: Some(PrincipalId::new(uuid::Uuid::now_v7())),
            target: ClaimTarget::Ready {
                target: &(),
                spec: &SPEC,
                verifier: &identity.verifier,
                subject: &identity.subject,
            },
            lost: abandon.child_token(),
            stop: CancellationToken::new(),
            abandon,
        }
    }

    /// The claimed execution's queue.
    fn queue(&self) -> &MemoryQueue {
        &self.execution.queue
    }

    /// The writes of the claimed execution's progress.
    fn appends(&self) -> &MemoryWrites<Vec<vala_verify_history::Frame<'static>>> {
        &self.execution.history().appends
    }

    /// The states the engine ran from.
    ///
    /// # Panics
    /// Panics when the record is poisoned.
    fn runs(&self) -> Vec<ExecutionState> {
        self.runs.lock().expect("runs").clone()
    }

    /// Assert the engine never ran and storage was offered only the
    /// `writes` of the claims before it.
    ///
    /// # Panics
    /// Panics when either happened.
    fn assert_untouched(&self, writes: usize, case: &str) {
        assert!(self.runs().is_empty(), "{case}: the engine ran");
        let offered = self.appends().offered().len();
        assert_eq!(offered, writes, "{case}: a revision was written");
    }
}

impl ClaimHost for MemoryHost {
    type Target = ();
    type Recording = MemoryRecording;
    type Queue = MemoryQueue;

    /// The execution's progress, advanced under this claim's lease.
    fn progress(&self, _system: PrincipalId) -> SelectedProgress<MemoryRecording> {
        self.execution.progress(&self.lease)
    }

    /// Every stored frame, counting the read.
    ///
    /// # Errors
    /// Returns the configured [`StateError`].
    fn stored_frames(
        &self,
        _system: PrincipalId,
    ) -> impl Future<Output = Result<MemoryFrames, StateError>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        std::future::ready(match &self.unreadable {
            Some(error) => Err(error.clone()),
            None => Ok(self.execution.history().read()),
        })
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
                self.appends().refuse.store(true, Ordering::SeqCst);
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

    /// Complete by the selection's result identity.
    fn completion(&self, selected: &TerminalSelection) -> VerificationResultId {
        selected.result_id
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

/// A target refused with the code `verifier_unavailable`.
fn refused() -> ClaimTarget<'static, ()> {
    ClaimTarget::Refused {
        error: failure("verifier_unavailable", "the Verifier Card cannot be loaded"),
    }
}

/// The state and ending of a claim that held its state.
///
/// # Panics
/// Panics when `end` held none.
fn held(end: ClaimEnd<MemoryRecording>) -> (Live, Ending) {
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

/// Proves every claim's engine starts from exactly the selected state, read
/// once: a first claim from an execution nothing happened in, and a later one
/// from what the claim before it recorded.
///
/// # Panics
/// Panics when an engine starts from other state, or a claim reads again.
#[tokio::test]
async fn every_claim_starts_from_the_selected_state() {
    let completed = || EngineOutcome::Completed(passed().into());
    let waits = BTreeSet::from([slot("ci")]);
    let wait = |state: &Live| state.wait(waits.clone(), Vec::new()).expect("it waits");
    for (host, waiting) in [
        (MemoryHost::new(completed()), BTreeSet::new()),
        (MemoryHost::after(wait, completed()).await, waits.clone()),
    ] {
        let (_, ending) = held(host.claim().decide(&host, &HostWork::default()).await);
        assert!(matches!(ending, Ending::Decided(Decision::Selected(_))));
        assert_eq!(host.reads.load(Ordering::SeqCst), 1);
        assert_eq!(host.runs()[0].waiting, waiting);
        assert!(host.runs()[0].invocations.is_empty());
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
    for (error, code) in [
        (StateError::Busy, RUNTIME_BUSY),
        (
            StateError::Unavailable("down".to_owned()),
            STATE_UNAVAILABLE,
        ),
        (
            StateError::Incompatible("format 999".to_owned()),
            STATE_INCOMPATIBLE,
        ),
    ] {
        for case in ["runnable", "refused", "exhausted"] {
            let host = MemoryHost {
                unreadable: Some(error.clone()),
                ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
            };
            let mut claim = host.claim();
            match case {
                "refused" => claim.target = refused(),
                "exhausted" => claim.facts.exhausted = true,
                _ => {}
            }
            let ClaimEnd::Unrecovered(Requeue::Defer(error)) =
                claim.decide(&host, &HostWork::default()).await
            else {
                panic!("{case} {code}: the claim did not defer");
            };
            assert_eq!(error.code, code, "{case}");
            host.assert_untouched(0, case);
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
    let host = MemoryHost {
        engine: Engine::BreaksState,
        ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
    };
    let mut claim = host.claim();
    claim.facts.attempt = claim.facts.max_attempts;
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
    let cancel = |state: &Live| {
        let status = VerificationExecutionStatus::Cancelled;
        let recorded = state.fail(status, &failure("recorded", "recorded"));
        recorded.expect("it is decided");
    };
    let idle = || EngineOutcome::Completed(passed().into());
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
        let decide = async |host: &MemoryHost| {
            let mut claim = host.claim();
            claim.facts.exhausted = exhausted;
            if expired {
                claim.facts.remaining = Duration::ZERO;
            }
            if refuse {
                claim.target = refused();
            }
            held(claim.decide(host, &HostWork::default()).await)
        };
        let host = MemoryHost::after(cancel, idle()).await;
        let recorded = host.execution.stored().state.failure;
        let (_, ending) = decide(&host).await;
        assert_eq!(Some(failed(ending)), recorded, "{code}");
        host.assert_untouched(1, code);

        let host = MemoryHost::new(idle());
        let (state, ending) = decide(&host).await;
        let failure = failed(ending);
        assert_eq!(
            (failure.status, failure.error.code.as_str()),
            (status, code)
        );
        assert_eq!(state.snapshot().failure, Some(failure), "{code}");
        assert!(host.runs().is_empty(), "{code}: the engine ran");
    }
}

/// Proves nothing is recorded without someone to record it as: a missing
/// SYSTEM principal errors without a read, keeping a refused target's own
/// error.
///
/// # Panics
/// Panics when a claim reads, writes state, runs, or loses its error.
#[tokio::test]
async fn a_missing_principal_errors_unrecorded() {
    for (refuses, code) in [
        (false, SYSTEM_PRINCIPAL_MISSING),
        (true, "verifier_unavailable"),
    ] {
        let host = MemoryHost::new(EngineOutcome::Completed(passed().into()));
        let mut claim = host.claim();
        claim.system = None;
        if refuses {
            claim.target = refused();
        }
        let ClaimEnd::Unrecorded(error) = claim.decide(&host, &HostWork::default()).await else {
            panic!("{code}: the claim held a state");
        };
        assert_eq!(error.code, code);
        assert_eq!(host.reads.load(Ordering::SeqCst), 0, "{code}");
        host.assert_untouched(0, code);
    }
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
        let host = MemoryHost {
            engine: Engine::Stalls(owed),
            ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
        };
        let mut claim = host.claim();
        claim.facts.remaining = seconds(10);
        claim.facts.age = seconds(4);
        claim.target = ClaimTarget::Ready {
            target: &(),
            spec: &authored_spec,
            verifier: &host.execution.identity.verifier,
            subject: &host.execution.identity.subject,
        };
        tokio::time::advance(seconds(2)).await;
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
            let host = MemoryHost::new(EngineOutcome::classify(execution, cause));
            let mut claim = host.claim();
            claim.facts.attempt = attempt;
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

/// Proves an unreadable input spends an attempt, while unreadable evidence,
/// decisions and selected sources and memory pressure never do.
///
/// # Panics
/// Panics when a read failure ends otherwise.
#[test]
fn only_an_unreadable_input_spends_an_attempt() {
    for (read, retries) in [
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
        let earlier = |state: &Live| {
            let reached = state.wait(BTreeSet::new(), vec![occurrence("earlier")]);
            reached.expect("it waits");
        };
        let parked =
            EngineOutcome::Parked(BTreeSet::from([slot("ci")]), vec![occurrence("sign-off")]);
        let host = MemoryHost {
            decided: decided.clone(),
            ..MemoryHost::after(earlier, parked).await
        };
        let mut claim = host.claim();
        claim.facts.remaining = remaining;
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
/// admitted input already owns what the Verifier declares.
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
    let (_, ending) = held(host.claim().decide(&host, &HostWork::default()).await);
    let Ending::Decided(Decision::Selected(selected)) = ending else {
        panic!("no outcome was selected: {ending:?}");
    };
    let kept: Vec<_> = selected.outcome.evidence.keys().cloned().collect();
    assert_eq!(kept, [slot("fetched")]);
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

/// Run `claim` to the settlement of `host`'s lease.
///
/// # Panics
/// Panics when the queue never commits it.
async fn settled(claim: Claim<'_, ()>, host: &MemoryHost) -> Settled {
    let mut lease = host.lease.clone();
    let end = claim.run(host, &mut lease).await;
    end.expect("the claim settles")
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
/// selected outcome each settle nothing, and each then commits as decided.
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
            ..MemoryHost::held(outcome)
        };
        let mut run = Box::pin(settled(host.claim(), &host));
        held_at(&mut run, &host.appends().arrived, case).await;
        assert_eq!(host.queue().offers(), 0, "{case}: settled early");
        host.appends().release.add_permits(Semaphore::MAX_PERMITS);
        assert_eq!(run.await, expected);
        let settled = host.queue().settled();
        assert_eq!(settled.len(), 1, "{case}");
        let frames = host.appends().accepted();
        assert!(!frames.is_empty(), "{case}: progress was lost");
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
            ..MemoryHost::held(EngineOutcome::Parked(
                BTreeSet::from([slot("ci")]),
                Vec::new(),
            ))
        };
        let appends = host.appends();
        let claim = host.claim();
        let lost = claim.lost.clone();
        let mut run = Box::pin(settled(claim, &host));
        held_at(&mut run, &appends.arrived, "park").await;
        if refused {
            appends.refuse.store(true, Ordering::SeqCst);
            appends.release.add_permits(1);
            assert_eq!(run.await, Settled::Retrying);
            assert_eq!(settled_code(host.queue()), EXECUTION_INTERRUPTED);
        } else {
            lost.cancel();
            assert_eq!(run.await, Settled::Stale);
            assert_eq!(host.queue().offers(), 0);
        }
    }
}

/// Proves an outcome is selected once: when the claim that selected it never
/// settles, the next one completes with the recorded identity without running
/// the engine or writing, even when its target is refused or its attempts and
/// deadline are spent.
///
/// # Panics
/// Panics when a later claim runs again, writes, or completes another
/// selection.
#[tokio::test]
async fn a_selection_completes_whatever_its_next_claim_finds() {
    for case in ["runnable", "refused", "exhausted"] {
        let select = |state: &Live| {
            let selected = state.select(passed().into(), Utc::now());
            selected.expect("it is decided");
        };
        let idle = EngineOutcome::Completed(passed().into());
        let host = MemoryHost::after(select, idle).await;
        let selected = host.execution.stored().state.terminal;
        let selected = selected.expect("a recorded selection");
        let mut claim = host.claim();
        match case {
            "refused" => claim.target = refused(),
            "exhausted" => {
                claim.facts.exhausted = true;
                claim.facts.remaining = Duration::ZERO;
            }
            _ => {}
        }
        assert_eq!(settled(claim, &host).await, Settled::Completed, "{case}");
        assert_eq!(
            host.queue().settled(),
            [ClaimSettlement::Complete(selected.result_id)],
            "{case}"
        );
        host.assert_untouched(1, case);
    }
}

/// Proves the lease fences settlement: a claim another one superseded while
/// it was offering its settlement changes nothing, and the holder completes
/// the execution once with the same result.
///
/// # Panics
/// Panics when the superseded claim commits or the holder cannot.
#[tokio::test(start_paused = true)]
async fn a_superseded_claim_settles_nothing() {
    let completed = || EngineOutcome::Completed(passed().into());
    let first = MemoryHost::new(completed());
    let queue = first.queue();
    queue.fail_next(1);
    let (end, second) = tokio::join!(settled(first.claim(), &first), async {
        while queue.offers() == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        queue.expire();
        MemoryHost::claiming(Arc::clone(&first.execution), completed())
    });
    assert_eq!(end, Settled::Stale);
    assert_eq!(queue.settled(), []);

    assert_eq!(settled(second.claim(), &second).await, Settled::Completed);
    let selected = first.execution.history().appends.accepted();
    assert_eq!(selected.len(), 1, "the outcome was selected again");
    assert!(second.runs().is_empty(), "the outcome was judged again");
    assert_eq!(queue.settled().len(), 1);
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
        let host = MemoryHost {
            engine: Engine::Stalls(seconds(5)),
            ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
        };
        let queue = host.queue();
        let claim = host.claim();
        let interrupt = if abandoned {
            &claim.abandon
        } else {
            &claim.lost
        }
        .clone();
        let started = Instant::now();
        let (end, ()) = tokio::join!(settled(claim, &host), async {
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
    }
}

/// Proves a settlement that cannot commit is offered again with doubling
/// waits until the queue commits it or the lease is lost.
///
/// # Panics
/// Panics when the claim gives up early or outlives its lease.
#[tokio::test(start_paused = true)]
async fn a_failed_settlement_is_offered_again_while_the_lease_holds() {
    let host = MemoryHost::new(EngineOutcome::Completed(passed().into()));
    host.queue().fail_next(3);
    let started = Instant::now();
    assert_eq!(settled(host.claim(), &host).await, Settled::Completed);
    let waited = started.elapsed();
    assert!(
        waited >= SETTLE_INITIAL * 7 && waited < SETTLE_INITIAL * 8,
        "waited {waited:?}"
    );
    assert_eq!(host.queue().offers(), 4);

    let host = MemoryHost::new(EngineOutcome::Completed(passed().into()));
    host.queue().fail_next(usize::MAX);
    let (claim, mut lease) = (host.claim(), host.lease.clone());
    let lost = claim.lost.clone();
    let (end, ()) = tokio::join!(claim.run(&host, &mut lease), async {
        tokio::time::sleep(Duration::from_mins(1)).await;
        lost.cancel();
    });
    end.expect_err("a lost lease ends the offers");
    let offers = host.queue().offers();
    assert!(
        offers >= 12,
        "{offers} offers in a minute: the wait is bounded"
    );
    assert_eq!(host.queue().settled(), []);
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
        let host = MemoryHost::new(outcome);
        let claim = host.claim();
        claim.stop.cancel();
        assert_eq!(settled(claim, &host).await, expected);
    }

    let host = MemoryHost {
        engine: Engine::Stalls(Duration::ZERO),
        ..MemoryHost::new(EngineOutcome::Completed(passed().into()))
    };
    let claim = host.claim();
    let abandon = claim.abandon.clone();
    let (end, ()) = tokio::join!(settled(claim, &host), async {
        tokio::task::yield_now().await;
        abandon.cancel();
    });
    assert_eq!(end, Settled::Released);
    let runnable = host.queue().runnable();
    assert_eq!(runnable.len(), 1, "another process can claim it");
}

/// Proves an exhausted claim, with no attempt to spend or give back, keeps
/// its lease when its state cannot be read or its process abandons it, so
/// another claim ends it truthfully.
///
/// # Panics
/// Panics when the claim settles.
#[tokio::test]
async fn an_exhausted_claim_never_requeues() {
    let idle = || EngineOutcome::Completed(passed().into());
    let host = MemoryHost {
        unreadable: Some(StateError::Busy),
        ..MemoryHost::new(idle())
    };
    let mut claim = host.claim();
    claim.facts.exhausted = true;
    assert_eq!(settled(claim, &host).await, Settled::Stale);
    assert_eq!(host.queue().offers(), 0);

    let host = MemoryHost::held(idle());
    let mut claim = host.claim();
    claim.facts.exhausted = true;
    let abandon = claim.abandon.clone();
    let mut run = Box::pin(settled(claim, &host));
    held_at(&mut run, &host.appends().arrived, "exhausted").await;
    abandon.cancel();
    assert_eq!(run.await, Settled::Stale);
    assert_eq!(host.queue().offers(), 0);
}
