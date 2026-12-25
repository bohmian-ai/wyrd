//! The process engine over an in-memory host: real graph runs, stored
//! records and bounded capacity, with no server.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use wyrd_spec::card::verifier::{Action, Check};
use wyrd_spec::ids::CardUid;

use super::*;
use crate::InMemoryTraceSource;
use crate::blocks::{
    ActionExecutor, ActionOutput, BlockCall, BlockError, CheckExecutor, CheckOutput,
};

/// The host's direct execution timeout.
const TIMEOUT: Duration = Duration::from_mins(1);

/// Records one execution stages: its input and its result.
const SLOTS: u32 = 2;

/// One request's context: whether its caller may run Verifiers.
struct Caller {
    /// Whether [`ExecutionResources::authorize`] allows the caller.
    may_run: bool,
}

/// A caller allowed to run every Verifier.
const RUNNER: Caller = Caller { may_run: true };

/// The target the in-memory host resolves.
#[derive(Clone)]
struct MemoryTarget {
    /// Exact Verifier reference.
    verifier: CardRef,
    /// The Verifier's spec.
    spec: Arc<VerifierSpec>,
    /// Exact subject reference.
    subject: CardRef,
}

/// Block executors of a host without delegated work: an action never
/// finishes and a delegated check is refused.
struct Undelegated;

#[async_trait]
impl ActionExecutor for Undelegated {
    /// Wait forever.
    ///
    /// # Errors
    /// Never returns.
    async fn execute(&self, _call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError> {
        std::future::pending().await
    }
}

#[async_trait]
impl CheckExecutor for Undelegated {
    /// Refuse the check.
    ///
    /// # Errors
    /// Always returns [`BlockError::Terminal`].
    async fn execute(&self, _call: BlockCall<'_, Check>) -> Result<CheckOutput, BlockError> {
        Err(BlockError::Terminal {
            reason: "this host runs no delegated check".to_owned(),
        })
    }
}

/// In-memory targets, budget and capacity.
struct MemoryResources {
    /// The one registered target; `None` resolves nothing.
    target: Option<MemoryTarget>,
    /// How long a lookup takes.
    lookup: Duration,
    /// Whether the ingress budget admits work.
    ingress: bool,
    /// Direct execution capacity.
    capacity: Arc<Semaphore>,
    /// Every stage the engine reached, in order.
    stages: Mutex<Vec<&'static str>>,
}

impl MemoryResources {
    /// Resources for `spec` with one free direct execution.
    ///
    /// # Panics
    /// Panics when `spec` is not a valid Verifier spec.
    fn new(spec: Value) -> Self {
        Self {
            target: Some(MemoryTarget {
                verifier: reference("Verifier"),
                spec: Arc::new(serde_json::from_value(spec).expect("Verifier spec")),
                subject: reference("Service"),
            }),
            lookup: Duration::ZERO,
            ingress: true,
            capacity: Arc::new(Semaphore::new(1)),
            stages: Mutex::default(),
        }
    }

    /// Note that the engine reached `stage`.
    ///
    /// # Panics
    /// Panics when another stage panicked while holding the lock.
    fn reached(&self, stage: &'static str) {
        self.stages.lock().expect("stages").push(stage);
    }
}

impl ExecutionResources<Caller> for MemoryResources {
    type Target = MemoryTarget;
    type Permit = OwnedSemaphorePermit;

    /// [`TIMEOUT`].
    fn direct_timeout(&self) -> Duration {
        TIMEOUT
    }

    /// The registered target, after the lookup delay.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationTargetNotFound`] without one.
    async fn resolve(
        &self,
        _call: &Caller,
        _request: &VerificationRequest,
    ) -> Result<MemoryTarget, WyrdError> {
        self.reached("resolve");
        tokio::time::sleep(self.lookup).await;
        self.target
            .clone()
            .ok_or_else(|| WyrdError::VerificationTargetNotFound {
                message: "no such target".to_owned(),
                details: json!({}),
            })
    }

    /// Every field of `target`.
    fn target(target: &MemoryTarget) -> DirectTarget<'_> {
        DirectTarget {
            verifier: &target.verifier,
            spec: &target.spec,
            subject: &target.subject,
        }
    }

    /// Allow exactly a caller that may run Verifiers.
    ///
    /// # Errors
    /// Returns [`WyrdError::PermissionDeniedRbac`] for any other caller.
    fn authorize(
        &self,
        call: &Caller,
        _request: &VerificationRequest,
        _execution_id: ExecutionId,
        _target: Option<&MemoryTarget>,
    ) -> Result<(), WyrdError> {
        self.reached("authorize");
        if call.may_run {
            return Ok(());
        }
        Err(WyrdError::PermissionDeniedRbac {
            message: "denied".to_owned(),
            details: json!({}),
        })
    }

    /// Admit while the budget is open.
    ///
    /// # Errors
    /// Returns [`WyrdError::ResourceBudgetExceeded`] when it is closed.
    async fn admit_ingress(&self, _call: &Caller) -> Result<(), WyrdError> {
        self.reached("ingress");
        if self.ingress {
            return Ok(());
        }
        Err(WyrdError::ResourceBudgetExceeded {
            message: "ingress is exhausted".to_owned(),
            details: json!({}),
        })
    }

    /// Take the one direct execution.
    ///
    /// # Errors
    /// Returns [`WyrdError::ServiceUnavailable`] while it is taken.
    fn admit_capacity(&self, _call: &Caller) -> Result<OwnedSemaphorePermit, WyrdError> {
        self.reached("capacity");
        Arc::clone(&self.capacity)
            .try_acquire_owned()
            .map_err(|_| WyrdError::ServiceUnavailable {
                message: "no direct execution is free".to_owned(),
                details: json!({}),
            })
    }

    /// The production graph over [`Undelegated`] executors.
    ///
    /// # Errors
    /// Never fails.
    fn bind(
        &self,
        _call: &Caller,
        _request: &VerificationRequest,
        _target: &MemoryTarget,
    ) -> Result<VerificationGraph, WyrdError> {
        self.reached("bind");
        let blocks = Arc::new(Undelegated);
        Ok(VerificationGraph::new(
            Arc::clone(&blocks) as Arc<dyn ActionExecutor>,
            blocks,
            Arc::new(InMemoryTraceSource::default()),
            NonZeroUsize::MIN,
        ))
    }

    /// `future` itself.
    fn scope<F, T>(&self, _call: &Caller, future: F) -> impl Future<Output = T> + Send
    where
        F: Future<Output = T> + Send,
        T: Send,
    {
        self.reached("scope");
        future
    }
}

/// One stored execution, exactly as the engine recorded it.
struct Stored {
    /// The recorded execution identity.
    execution_id: ExecutionId,
    /// The recorded original inputs.
    inputs: Value,
    /// The recorded ordered detail with engine-added evidence.
    outcome: Value,
}

/// In-memory recording holding [`SLOTS`] records at most.
struct MemoryRecording {
    /// Free record slots.
    slots: Arc<Semaphore>,
    /// Every stored execution, oldest first.
    stored: Mutex<Vec<Stored>>,
}

impl Default for MemoryRecording {
    /// Room for one execution's records.
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(SLOTS as usize)),
            stored: Mutex::default(),
        }
    }
}

impl VerificationRecording<Caller> for MemoryRecording {
    type Reservation = OwnedSemaphorePermit;

    /// Take both slots, or neither.
    ///
    /// # Errors
    /// Returns [`WyrdError::VerificationStagingFull`] when fewer are free.
    fn reserve(&self, _call: &Caller) -> Result<OwnedSemaphorePermit, WyrdError> {
        Arc::clone(&self.slots)
            .try_acquire_many_owned(SLOTS)
            .map_err(|_| WyrdError::VerificationStagingFull {
                message: "no record slots are free".to_owned(),
                details: json!({}),
            })
    }

    /// Store the record's values and free its slots.
    ///
    /// # Panics
    /// Panics when a value does not serialize or the store is poisoned.
    fn record(&self, _call: &Caller, _held: OwnedSemaphorePermit, record: DirectRecord<'_>) {
        self.stored.lock().expect("store").push(Stored {
            execution_id: record.execution_id,
            inputs: serde_json::to_value(&record.request.inputs).expect("inputs serialize"),
            outcome: serde_json::to_value(record.outcome).expect("outcome serializes"),
        });
    }
}

/// The exact reference of the static `kind` Card.
///
/// # Panics
/// Panics when the static reference is invalid.
fn reference(kind: &str) -> CardRef {
    serde_json::from_value(json!({
        "kind": kind, "name": "direct", "version": "1.0.0",
        "uid": CardUid::from_uuid(uuid::Uuid::now_v7()).expect("a v7 UUID is a Card UID"),
    }))
    .expect("static reference")
}

/// The pinned assertion that the inline `answer` equals 1.
fn answer_is_one() -> Value {
    json!({
        "inputs": { "answer": { "type": "json" } },
        "requirements": [{
            "id": "answer-is-one",
            "statement": "The answer is one.",
            "check": { "kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1 }
        }]
    })
}

/// A Verifier whose one step never finishes, limited to `timeout` seconds.
fn unfinished(timeout: Option<u32>) -> Value {
    let mut spec = json!({
        "steps": [{
            "id": "wait",
            "action": { "kind": "code", "entrypoint": "f",
                        "source": { "inline": "def f():\n    pass" } }
        }],
        "requirements": [{
            "id": "waited", "statement": "The step answers.",
            "check": { "kind": "assert", "path": "steps.wait.output", "operator": "is_not_null" }
        }]
    });
    if let Some(seconds) = timeout {
        spec["limits"] = json!({ "timeout_seconds": seconds });
    }
    spec
}

/// A request over the JSON `inputs`.
///
/// # Panics
/// Panics when an input is not a valid declaration.
fn request(inputs: Value) -> VerificationRequest {
    let uid = || CardUid::from_uuid(uuid::Uuid::now_v7()).expect("a v7 UUID is a Card UID");
    serde_json::from_value(json!({
        "verifier_card_uid": uid(), "card_uid": uid(), "inputs": inputs,
    }))
    .expect("a valid request")
}

/// The `answer` declaration of `value`.
fn answer(value: u64) -> Value {
    json!({ "answer": { "kind": "json", "value": value } })
}

/// Assert `engine` holds no reservation or capacity and stored nothing.
///
/// # Panics
/// Panics when anything is still held or stored.
fn assert_released(engine: &VerificationEngine<MemoryResources, MemoryRecording>, case: &str) {
    assert_eq!(
        engine.recording.slots.available_permits(),
        SLOTS as usize,
        "{case}: the reservation is released once"
    );
    assert_eq!(
        engine.resources.capacity.available_permits(),
        1,
        "{case}: the capacity is released once"
    );
    assert!(
        engine.recording.stored.lock().expect("store").is_empty(),
        "{case}: nothing is recorded"
    );
}

/// One engine judges the pinned assertion with the production graph: 1
/// passes and 2 fails, each call under its own identity, answering the
/// compact form of the ordered detail it stored beside the original input.
///
/// # Panics
/// Panics when a verdict, identity, or stored value differs.
#[tokio::test]
async fn assertions_judge_and_record_without_a_server() {
    let engine = VerificationEngine::new(
        MemoryResources::new(answer_is_one()),
        MemoryRecording::default(),
    );
    let target = engine.resources.target.clone().expect("a target");
    let mut ids = BTreeSet::new();
    for (value, verdict, reason) in [
        (1, "passed", "the comparison held"),
        (2, "failed", "operator Equals returned false"),
        (1, "passed", "the comparison held"),
    ] {
        let result = engine
            .execute(&RUNNER, request(answer(value)), Instant::now())
            .await
            .expect("the Verifier judges");
        assert_eq!(result.verifier, target.verifier);
        assert_eq!(result.subject, target.subject);
        assert!(
            ids.insert(result.execution_id.to_string()),
            "a fresh identity"
        );

        let requirement = json!({
            "id": "answer-is-one",
            "statement": "The answer is one.",
            "outcome": verdict,
            "reason": reason,
            "actual": value,
        });
        assert_eq!(
            serde_json::to_value(&result.outcome).expect("outcome serializes"),
            json!({ "verdict": verdict, "requirements": [requirement] })
        );
        let mut detail = requirement;
        detail["check"] = answer_is_one()["requirements"][0]["check"].clone();
        let stored = engine.recording.stored.lock().expect("store").pop();
        let stored = stored.expect("one record per call");
        assert_eq!(stored.execution_id, result.execution_id);
        assert_eq!(stored.inputs, answer(value), "the original input");
        assert_eq!(
            stored.outcome,
            json!({
                "verdict": verdict, "requirements": [detail], "steps": [], "evidence": {},
            })
        );
        assert_released(&engine, verdict);
    }
}

/// Refusals come in order and leave nothing behind: a target or permission
/// refusal before anything is reserved, both record slots together before
/// the ingress budget is asked, then ingress, capacity, and input
/// conformance, each releasing what was taken before it.
///
/// # Panics
/// Panics when a refusal, its order, or what it leaves held differs.
#[tokio::test]
async fn refusals_come_in_order_and_release_everything() {
    let denied = Caller { may_run: false };
    let judged = [
        "resolve",
        "authorize",
        "ingress",
        "capacity",
        "bind",
        "scope",
    ];

    // No target: the reason is only for a caller that may run something.
    for (caller, code) in [
        (&RUNNER, "WYRD_VERIFICATION_404_TARGET_NOT_FOUND"),
        (&denied, "WYRD_PERMISSION_403_DENIED_RBAC"),
    ] {
        let resources = MemoryResources {
            target: None,
            ..MemoryResources::new(answer_is_one())
        };
        let engine = VerificationEngine::new(resources, MemoryRecording::default());
        refused(&engine, caller, answer(1), "refused", code, &judged[..2]).await;
        assert_released(&engine, code);
    }

    let engine = |ingress| {
        VerificationEngine::new(
            MemoryResources {
                ingress,
                ..MemoryResources::new(answer_is_one())
            },
            MemoryRecording::default(),
        )
    };
    let open = engine(true);
    let code = "WYRD_PERMISSION_403_DENIED_RBAC";
    refused(&open, &denied, answer(1), "refused", code, &judged[..2]).await;
    assert_released(&open, code);

    // One free slot of two is full, whatever the later stages would say.
    let closed = engine(false);
    let slot = Arc::clone(&closed.recording.slots).try_acquire_owned();
    let code = "WYRD_VERIFICATION_429_STAGING_FULL";
    refused(&closed, &RUNNER, answer(1), "refused", code, &judged[..2]).await;
    assert_eq!(
        closed.recording.slots.available_permits(),
        1,
        "the free slot was not taken alone"
    );
    drop(slot);
    let code = "WYRD_USAGE_429_BUDGET_EXCEEDED";
    refused(&closed, &RUNNER, answer(1), "refused", code, &judged[..3]).await;
    assert_released(&closed, code);

    let running = Arc::clone(&open.resources.capacity).try_acquire_owned();
    let code = "WYRD_SERVER_503_SERVICE_UNAVAILABLE";
    refused(&open, &RUNNER, answer(1), "unavailable", code, &judged[..4]).await;
    drop(running);
    assert_released(&open, code);
    let undeclared = json!({ "other": { "kind": "json", "value": 1 } });
    let code = "WYRD_VERIFICATION_400_INPUT_INVALID";
    refused(&open, &RUNNER, undeclared, "refused", code, &judged).await;
    assert_released(&open, code);
}

/// Assert `engine` refuses `caller`'s `inputs` as `outcome` with `code` after
/// reaching exactly `stages`.
///
/// # Panics
/// Panics when the call succeeds or any of them differs.
async fn refused(
    engine: &VerificationEngine<MemoryResources, MemoryRecording>,
    caller: &Caller,
    inputs: Value,
    outcome: &str,
    code: &str,
    stages: &[&str],
) {
    engine.resources.stages.lock().expect("stages").clear();
    let error = engine
        .execute(caller, request(inputs), Instant::now())
        .await
        .expect_err("the call is refused");
    assert_eq!(error.outcome(), outcome, "{code}");
    assert_eq!(WyrdError::from(error).code(), code);
    assert_eq!(
        *engine.resources.stages.lock().expect("stages"),
        stages,
        "{code}"
    );
}

/// The deadline counts from arrival, target loading included, and the
/// Verifier's limit can only bring it forward; either expiry releases
/// everything and records nothing.
///
/// # Panics
/// Panics when a call ends at another time or anything stays held.
#[tokio::test(start_paused = true)]
async fn deadlines_run_from_arrival_and_only_tighten() {
    for (limit, lookup, ends) in [
        (None, 30, TIMEOUT),
        (Some(45), 30, Duration::from_secs(45)),
        (Some(90), 30, TIMEOUT),
        (None, 90, TIMEOUT),
    ] {
        let resources = MemoryResources {
            lookup: Duration::from_secs(lookup),
            ..MemoryResources::new(unfinished(limit))
        };
        let engine = VerificationEngine::new(resources, MemoryRecording::default());
        let arrived = Instant::now();
        // The request already spent ten seconds before the engine saw it.
        tokio::time::advance(Duration::from_secs(10)).await;
        let error = engine
            .execute(&RUNNER, request(json!({})), arrived)
            .await
            .expect_err("the step never finishes");
        let case = format!("limit {limit:?}, lookup {lookup}s");
        assert_eq!(error.outcome(), "timed_out", "{case}");
        assert_eq!(arrived.elapsed().as_secs(), ends.as_secs(), "{case}");
        assert_released(&engine, &case);
    }
}

/// Dropping a call while its graph runs, as a disconnect does, releases its
/// reservation and capacity and records nothing.
///
/// # Panics
/// Panics when the call never reached its graph or anything stays held.
#[tokio::test(start_paused = true)]
async fn a_dropped_call_releases_everything() {
    let engine = VerificationEngine::new(
        MemoryResources::new(unfinished(None)),
        MemoryRecording::default(),
    );
    let call = engine.execute(&RUNNER, request(json!({})), Instant::now());
    tokio::time::timeout(Duration::from_secs(1), call)
        .await
        .expect_err("the call is dropped mid-graph");
    assert_eq!(
        engine.resources.stages.lock().expect("stages").last(),
        Some(&"scope")
    );
    assert_released(&engine, "disconnect");
}
