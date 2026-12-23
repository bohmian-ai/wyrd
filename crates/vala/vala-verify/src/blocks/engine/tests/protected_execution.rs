//! Focused execution evidence for W7, including checkpoint replay.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// Observe actual dispatch identities and cancellation of a pending action.
struct Observed {
    script: Arc<Script>,
    actions: Mutex<Vec<Producer>>,
    checks: Mutex<Vec<Producer>>,
    cancelled: AtomicUsize,
}

struct Cancelled<'a>(&'a AtomicUsize);

impl Drop for Cancelled<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ActionExecutor for Observed {
    async fn execute(&self, call: BlockCall<'_, Action>) -> Result<ActionOutput, BlockError> {
        self.actions.lock().expect("actions").push(call.producer());
        if call.id.as_str() == "slow" {
            let _cancelled = Cancelled(&self.cancelled);
            return std::future::pending().await;
        }
        ActionExecutor::execute(self.script.as_ref(), call).await
    }
}

#[async_trait]
impl CheckExecutor for Observed {
    async fn execute(&self, call: BlockCall<'_, Check>) -> Result<CheckOutput, BlockError> {
        self.checks.lock().expect("checks").push(call.producer());
        CheckExecutor::execute(self.script.as_ref(), call).await
    }
}

/// Count writes as well as preserving the checkpoint for a replay.
#[derive(Default)]
struct ObservedLedger {
    inner: Ledger,
    begins: Mutex<Vec<Producer>>,
    settles: Mutex<Vec<Producer>>,
}

#[async_trait]
impl Checkpoints for ObservedLedger {
    async fn begin(&self, producer: &Producer) -> Result<(), String> {
        self.begins.lock().expect("begins").push(producer.clone());
        self.inner.begin(producer).await
    }

    async fn forget(&self, producer: &Producer, spent: u32) -> Result<(), String> {
        self.inner.forget(producer, spent).await
    }

    fn spent(&self, producer: &Producer, spent: u32) {
        self.inner.spent(producer, spent);
    }

    async fn settle(
        &self,
        producer: &Producer,
        value: Retained<InvocationSettlement>,
    ) -> Result<(), String> {
        self.settles.lock().expect("settles").push(producer.clone());
        self.inner.settle(producer, value).await
    }

    async fn control(&self, control: &ControlRecord) -> Result<(), String> {
        self.inner.control(control).await
    }

    async fn reached(&self, occurrence: &ApprovalOccurrence) -> Result<(), String> {
        self.inner.reached(occurrence).await
    }

    fn waits(&self, waits: &[InputWait]) -> Result<(), String> {
        self.inner.waits(waits)
    }
}

fn producer(id: &str, item: Option<u32>, iteration: Option<u32>, attempt: u32) -> Producer {
    Producer {
        step_id: TaskId::new(id).expect("task"),
        item_index: item,
        iteration_index: iteration,
        attempt,
    }
}

fn observed_engine(observed: &Arc<Observed>) -> VerificationEngine {
    VerificationEngine::new(
        Arc::clone(observed) as Arc<dyn ActionExecutor>,
        Arc::clone(observed) as Arc<dyn CheckExecutor>,
        Arc::new(InMemoryTraceSource::new()),
        NonZeroUsize::new(8).expect("positive"),
    )
}

/// Retries, timed-out cancellations, skipped and empty steps, and the
/// item/iteration grid all produce exactly their declared results. Replaying
/// the committed execution performs no additional dispatch or settlement.
#[tokio::test(start_paused = true)]
async fn attempts_occurrences_and_replay_are_exactly_once() {
    let retryable = || BlockError::Retryable {
        reason: "temporary".to_owned(),
    };
    let present = |id: &str, path: &str| {
        json!({"id":id,"statement":id,
        "check":{"kind":"assert","path":path,"operator":"is_not_null"}})
    };
    let spec = verifier(json!({
        "inputs":{"answer":{"type":"json"}},
        "steps":[
            {"id":"retry", "retries":2, "action":code_action(json!({}))},
            {"id":"slow", "timeout_seconds":2, "retries":1, "action":code_action(json!({})),
                "requirements":[present("slow-check", "inputs.answer")]},
            {"id":"broken", "action":code_action(json!({})),
                "requirements":[present("broken-check", "inputs.answer")]},
            {"id":"skipped", "when":{"path":"inputs.answer.enabled","operator":"equals","expected":true},
                "action":code_action(json!({})), "requirements":[present("skipped-check", "inputs.answer")]},
            {"id":"after-broken", "action":code_action(json!({"x":"steps.broken.output"})),
                "requirements":[present("after-broken-check", "inputs.answer")]},
            {"id":"tail-broken", "action":code_action(json!({"x":"steps.after-broken.output"})),
                "requirements":[present("tail-broken-check", "inputs.answer")]},
            {"id":"after-slow", "action":code_action(json!({"x":"steps.slow.output"})),
                "requirements":[present("after-slow-check", "inputs.answer")]},
            {"id":"tail-slow", "action":code_action(json!({"x":"steps.after-slow.output"})),
                "requirements":[present("tail-slow-check", "inputs.answer")]},
            {"id":"after-skipped", "action":code_action(json!({"x":"steps.skipped.output"})),
                "requirements":[present("after-skipped-check", "inputs.answer")]},
            {"id":"tail-skipped", "action":code_action(json!({"x":"steps.after-skipped.output"})),
                "requirements":[present("tail-skipped-check", "inputs.answer")]},
            {"id":"empty", "foreach":{"items":"inputs.answer.empty","max_items":2},
                "action":code_action(json!({}))},
            {"id":"grid", "foreach":{"count":2},
                "repeat":{"max_iterations":3,"until":{"path":"iteration.output.n","operator":"greater_than_or_equals","expected":1}},
                "action":code_action(json!({"n":"iteration.index","i":"item_index"})),
                "requirements":[{"id":"grid-check","statement":"grid-check", "check":code_check(json!({"n":"steps.grid.output.n"}))}]}
        ],
        "requirements":[{"id":"empty-check","statement":"empty-check",
            "check":{"kind":"assert","each":"steps.empty.output[*]","operator":"is_not_null"}}]
    }));
    let observed = Arc::new(Observed {
        script: Arc::new(Script {
            actions: HashMap::from([
                (
                    "retry",
                    Behavior::Attempts(vec![retryable(), retryable()], json!({"ok":true})),
                ),
                (
                    "broken",
                    Behavior::Attempts(
                        vec![BlockError::Terminal {
                            reason: "terminal".to_owned(),
                        }],
                        json!({}),
                    ),
                ),
                ("grid", echo(&[])),
            ]),
            checks: HashMap::from([(
                "grid-check",
                Ok(verdict(VerificationVerdict::Passed, json!([]))),
            )]),
            ..Script::default()
        }),
        actions: Mutex::default(),
        checks: Mutex::default(),
        cancelled: AtomicUsize::new(0),
    });
    let ledger = Arc::new(ObservedLedger::default());
    let engine = observed_engine(&observed).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let inputs = json!({"answer":{"empty":[],"enabled":false}});
    let outcome = run(&engine, &spec, inputs.clone()).await.expect("outcome");
    assert_eq!(
        (
            step(&outcome, "retry").status,
            step(&outcome, "retry").attempts
        ),
        (StepStatus::Succeeded, 3)
    );
    assert_eq!(
        (
            step(&outcome, "slow").status,
            step(&outcome, "slow").attempts,
            step(&outcome, "slow").reason.as_deref()
        ),
        (StepStatus::Failed, 2, Some("timed out"))
    );
    assert_eq!(observed.cancelled.load(Ordering::SeqCst), 2);
    assert_eq!(step(&outcome, "broken").status, StepStatus::Failed);
    assert_eq!(step(&outcome, "skipped").status, StepStatus::Skipped);
    assert_eq!(
        (
            step(&outcome, "empty").status,
            step(&outcome, "empty").output.clone()
        ),
        (StepStatus::Succeeded, Some(json!([])))
    );
    assert_eq!(
        step(&outcome, "grid").output,
        Some(json!([{"n":1,"i":0},{"n":1,"i":1}]))
    );
    assert_eq!(outcome.requirements.len(), 14);
    for (id, cause) in [
        ("after-broken", "terminal"),
        ("tail-broken", "terminal"),
        ("after-slow", "timed out"),
        ("tail-slow", "timed out"),
        ("after-skipped", ""),
        ("tail-skipped", ""),
    ] {
        let descendant = step(&outcome, id);
        assert_eq!(
            (descendant.status, descendant.attempts),
            (StepStatus::Skipped, 0),
            "{id}"
        );
        assert!(descendant.output.is_none(), "{id}");
        let result = requirement(&outcome, &format!("{id}-check"));
        if !cause.is_empty() {
            assert!(result.reason.contains(cause), "{id}: {}", result.reason);
        }
    }
    let occurrences: BTreeMap<_, _> = outcome
        .requirements
        .iter()
        .map(|r| {
            (
                (
                    r.result.id.as_str(),
                    r.result.item_index,
                    r.result.iteration_index,
                ),
                r.result.outcome,
            )
        })
        .collect();
    assert_eq!(
        occurrences.len(),
        outcome.requirements.len(),
        "duplicate result occurrence"
    );
    let mut expected = BTreeMap::from([
        (("slow-check", None, None), RequirementOutcome::Inconclusive),
        (
            ("broken-check", None, None),
            RequirementOutcome::Inconclusive,
        ),
        (
            ("skipped-check", None, None),
            RequirementOutcome::NotApplicable,
        ),
        (
            ("empty-check", None, None),
            RequirementOutcome::Inconclusive,
        ),
        (
            ("after-broken-check", None, None),
            RequirementOutcome::Inconclusive,
        ),
        (
            ("tail-broken-check", None, None),
            RequirementOutcome::Inconclusive,
        ),
        (
            ("after-slow-check", None, None),
            RequirementOutcome::Inconclusive,
        ),
        (
            ("tail-slow-check", None, None),
            RequirementOutcome::Inconclusive,
        ),
        (
            ("after-skipped-check", None, None),
            RequirementOutcome::NotApplicable,
        ),
        (
            ("tail-skipped-check", None, None),
            RequirementOutcome::NotApplicable,
        ),
    ]);
    let mut expected_begins = vec![
        producer("retry", None, None, 1),
        producer("retry", None, None, 2),
        producer("retry", None, None, 3),
        producer("slow", None, None, 1),
        producer("slow", None, None, 2),
        producer("broken", None, None, 1),
        producer("empty-check", None, None, 1),
    ];
    let mut expected_settles = vec![
        producer("retry", None, None, 3),
        producer("slow", None, None, 2),
        producer("broken", None, None, 1),
        producer("empty-check", None, None, 1),
    ];
    for item in 0..2 {
        for iteration in 0..2 {
            expected.insert(
                ("grid-check", Some(item), Some(iteration)),
                RequirementOutcome::Passed,
            );
            for id in ["grid", "grid-check"] {
                let p = producer(id, Some(item), Some(iteration), 1);
                expected_begins.push(p.clone());
                expected_settles.push(p);
            }
        }
    }
    assert_eq!(occurrences, expected);
    let sorted = |mut values: Vec<Producer>| {
        values.sort();
        values
    };
    assert_eq!(
        sorted(ledger.begins.lock().expect("begins").clone()),
        sorted(expected_begins)
    );
    assert_eq!(
        sorted(ledger.settles.lock().expect("settles").clone()),
        sorted(expected_settles)
    );
    let mut dispatched = observed.actions.lock().expect("actions").clone();
    dispatched.extend(observed.checks.lock().expect("checks").clone());
    let dispatched_blocks: Vec<_> = ledger
        .begins
        .lock()
        .expect("begins")
        .iter()
        .filter(|p| p.step_id.as_str() != "empty-check")
        .cloned()
        .collect();
    assert_eq!(sorted(dispatched.clone()), sorted(dispatched_blocks));
    let settlements_before_replay = ledger.settles.lock().expect("settles").clone();
    let before = ledger.inner.recorded();
    let replay = observed_engine(&observed)
        .with_checkpoints(Arc::clone(&ledger) as Arc<dyn Checkpoints>, &before);
    let replayed = run(&replay, &spec, inputs).await.expect("replayed outcome");
    assert_eq!(replayed.requirements, outcome.requirements);
    assert_eq!(replayed.verdict, outcome.verdict);
    let mut after = observed.actions.lock().expect("actions").clone();
    after.extend(observed.checks.lock().expect("checks").clone());
    assert_eq!(sorted(after), sorted(dispatched), "replay dispatched work");
    assert_eq!(
        *ledger.settles.lock().expect("settles"),
        settlements_before_replay,
        "replay settled work"
    );
    assert_eq!(
        observed.cancelled.load(Ordering::SeqCst),
        2,
        "replay cancelled work"
    );
    assert_eq!(
        ledger.begins.lock().expect("begins").len(),
        before.invocations.len()
    );
}

/// A whole-execution deadline cancels the live call and yields no invented
/// requirement result or committed settlement.
#[tokio::test(start_paused = true)]
async fn execution_deadline_cancels_without_synthetic_results() {
    let observed = Arc::new(Observed {
        script: Arc::new(Script::default()),
        actions: Mutex::default(),
        checks: Mutex::default(),
        cancelled: AtomicUsize::new(0),
    });
    let ledger = Arc::new(ObservedLedger::default());
    let engine = observed_engine(&observed).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let spec = verifier(
        json!({"steps":[{"id":"slow","retries":2,"action":code_action(json!({})),
        "requirements":[{"id":"check","statement":"check","check":code_check(json!({}))}]}]}),
    );
    assert!(matches!(
        run(&engine, &spec, json!({})).await,
        Err(EngineError::DeadlineExceeded)
    ));
    assert_eq!(observed.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(
        *ledger.begins.lock().expect("begins"),
        vec![producer("slow", None, None, 1)]
    );
    assert!(ledger.settles.lock().expect("settles").is_empty());
    assert!(observed.checks.lock().expect("checks").is_empty());
}

/// Exercise the rollup through the engine using actual judged requirements.
#[tokio::test(start_paused = true)]
async fn rollups_count_failed_and_inconclusive_once() {
    let script = Arc::new(Script {
        checks: HashMap::from([(
            "unknown",
            Err(BlockError::Terminal {
                reason: "unavailable".to_owned(),
            }),
        )]),
        ..Script::default()
    });
    let engine = engine(&script, InMemoryTraceSource::new(), 2);
    for (expected, decision, verdict) in [
        (2, json!("all"), VerificationVerdict::Failed),
        (1, json!("all"), VerificationVerdict::Inconclusive),
        (
            1,
            json!({"pass_rate":{"threshold":0.5}}),
            VerificationVerdict::Passed,
        ),
    ] {
        let spec = verifier(
            json!({"inputs":{"answer":{"type":"json"}}, "decide":decision,
            "requirements":[
                {"id":"assertion","statement":"assertion","check":{"kind":"assert","path":"inputs.answer","operator":"equals","expected":expected}},
                {"id":"unknown","statement":"unknown","check":code_check(json!({}))}
            ]}),
        );
        let outcome = run(&engine, &spec, json!({"answer":1}))
            .await
            .expect("outcome");
        assert_eq!(outcome.requirements.len(), 2);
        assert_eq!(
            requirement(&outcome, "assertion").outcome,
            if expected == 1 {
                RequirementOutcome::Passed
            } else {
                RequirementOutcome::Failed
            }
        );
        assert_eq!(
            requirement(&outcome, "unknown").outcome,
            RequirementOutcome::Inconclusive
        );
        assert_eq!(outcome.verdict, verdict);
    }
    assert_eq!(
        script
            .calls()
            .iter()
            .filter(|call| *call == "check:unknown")
            .count(),
        3
    );
}
