//! Restored progress, deferred inputs and approval waits.

use super::*;

/// A refused attempt record fails the execution before anything dispatches.
///
/// # Panics
/// Panics when a block is dispatched or the error differs.
#[tokio::test(start_paused = true)]
async fn a_refused_begin_dispatches_nothing() {
    let action = code_action(json!({"x": "inputs.answer"}));
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "review", "action": action}, {"id": "other", "action": action}]
    }));
    let script = Arc::new(Script::default());
    let ledger = Ledger {
        refuses: true,
        ..Ledger::default()
    };
    let refused = engine(&script, InMemoryTraceSource::new(), 4)
        .with_checkpoints(Arc::new(ledger), &ExecutionState::default());
    let result = run(&refused, &spec, json!({"answer": 1})).await;
    assert!(matches!(result, Err(EngineError::Checkpoint(reason)) if reason == "lease lost"));
    assert!(script.calls().is_empty());
}

/// A reclaimed execution restores a settled action and its requirement
/// without calling them again, retries an interrupted attempt within the
/// step's remaining retries, and fails a step whose interrupted attempts
/// spent them without dispatching it.
///
/// # Panics
/// Panics when a block runs again, an attempt is replenished, or a restored
/// result differs.
#[tokio::test(start_paused = true)]
async fn checkpoints_restore_settled_blocks_and_count_interrupted_attempts() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "review", "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [{"id": "agrees", "statement": "the review agrees",
                 "check": code_check(json!({"review": "steps.review.output"}))}]},
            {"id": "late", "retries": 1, "depends_on": ["review"],
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "stuck", "depends_on": ["review"],
             "action": code_action(json!({"x": "inputs.answer"}))}
        ]
    }));
    let passes = || Ok(verdict(VerificationVerdict::Passed, json!([])));
    let hung = Arc::new(Notify::new());
    let crashed = Arc::new(Script {
        actions: HashMap::from([
            ("review", Behavior::Attempts(Vec::new(), json!("reviewed"))),
            ("late", Behavior::Hang(Arc::clone(&hung))),
            ("stuck", Behavior::Hang(Arc::clone(&hung))),
        ]),
        checks: HashMap::from([("agrees", passes())]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let first = engine(&crashed, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    assert!(matches!(
        run(&first, &spec, json!({"answer": 1})).await,
        Err(EngineError::DeadlineExceeded)
    ));
    let settled = |task: &str, attempt| (task.to_owned(), attempt, true);
    let open = |task: &str, attempt| (task.to_owned(), attempt, false);
    assert_eq!(
        ledger.attempts(),
        vec![
            settled("agrees", 1),
            open("late", 1),
            settled("review", 1),
            open("stuck", 1)
        ]
    );

    let recovered = Arc::new(Script {
        actions: HashMap::from([("late", Behavior::Attempts(Vec::new(), json!("late")))]),
        ..Script::default()
    });
    let second = engine(&recovered, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ledger.recorded(),
    );
    let outcome = run(&second, &spec, json!({"answer": 1}))
        .await
        .expect("outcome");
    assert_eq!(recovered.calls(), vec!["action:late"]);
    assert_eq!(step(&outcome, "review").output, Some(json!("reviewed")));
    assert_eq!(step(&outcome, "review").attempts, 1);
    assert_eq!(
        requirement(&outcome, "agrees").step,
        Some(step(&outcome, "review").id.clone())
    );
    assert_eq!(
        (
            step(&outcome, "late").status,
            step(&outcome, "late").attempts
        ),
        (StepStatus::Succeeded, 2)
    );
    let stuck = step(&outcome, "stuck");
    assert_eq!(
        (stuck.status, stuck.attempts, stuck.reason.as_deref()),
        (StepStatus::Failed, 1, Some(ATTEMPTS_INTERRUPTED))
    );
    assert_eq!(
        ledger.attempts(),
        vec![
            settled("agrees", 1),
            open("late", 1),
            settled("late", 2),
            settled("review", 1),
            settled("stuck", 1)
        ]
    );
}

/// An admitted Agent check spends its invocation once dispatched: when the
/// execution is interrupted while the check runs, the reclaimed execution
/// with one Agent invocation finds it spent and does not call the check.
///
/// # Panics
/// Panics when the interrupted check is not recorded or recovery calls it
/// again.
#[tokio::test(start_paused = true)]
async fn interrupted_agent_checks_keep_their_invocation() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"max_agent_invocations": 1},
        "requirements": [{"id": "judged", "statement": "judged", "check": answer_agent()}]
    }));
    let passed = || {
        Ok(verdict(
            VerificationVerdict::Passed,
            json!([{"slot": "answer", "locator": {"json_pointer": "/text"}}]),
        ))
    };
    let stalled = Arc::new(Script {
        checks: HashMap::from([("judged", passed())]),
        held: HashMap::from([("judged", Arc::new(Notify::new()))]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let interrupted = run(
        &engine(&stalled, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": {"text": "a"}}),
    )
    .await;
    assert!(
        matches!(interrupted, Err(EngineError::DeadlineExceeded)),
        "{interrupted:?}"
    );
    assert_eq!(stalled.calls(), ["check:judged"]);
    assert_eq!(ledger.attempts(), [("judged".to_owned(), 1, false)]);

    let recovered = Arc::new(Script {
        checks: HashMap::from([("judged", passed())]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": {"text": "a"}}),
    )
    .await
    .expect("outcome");
    assert!(recovered.calls().is_empty(), "{:?}", recovered.calls());
    let judged = requirement(&outcome, "judged");
    assert_eq!(
        (judged.outcome, judged.reason.as_str()),
        (RequirementOutcome::Inconclusive, BUDGET_SPENT)
    );
}

/// A step reading a deferred slot whose evidence has not arrived waits with
/// its dependents and the whole-Verifier requirements, while an independent
/// step runs and settles; once nothing else can run, the engine reports the
/// slot it waits for. Run again with the evidence, it restores the settled
/// step without calling it again and judges the rest.
///
/// # Panics
/// Panics when a waiting block runs, the independent step does not, the
/// waiting slots differ, or the resumed run replays a settled block.
#[tokio::test(start_paused = true)]
async fn deferred_inputs_hold_only_their_consumers_until_supplied() {
    let assert = |id: &str, path: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": "is_not_null"}});
    let spec = verifier(json!({
        "inputs": {
            "answer": {"type": "json"},
            "ci": {"type": "json", "deferred": true},
            "later": {"type": "json", "deferred": true}
        },
        "steps": [
            {"id": "independent", "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [assert("independent-ran", "steps.independent.output")]},
            {"id": "read-ci", "action": code_action(json!({"ci": "inputs.ci"}))},
            {"id": "after-ci", "action": code_action(json!({"r": "steps.read-ci.output"}))}
        ],
        "requirements": [assert("ci-read", "steps.after-ci.output"), assert("later", "inputs.later")]
    }));
    let ledger = Arc::new(Ledger::default());
    let parked = Arc::new(Script::default());
    let first = engine(&parked, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let waiting = run(&first, &spec, json!({"answer": 1})).await;
    let Err(EngineError::Waiting { inputs: slots, .. }) = waiting else {
        panic!("the execution waits: {waiting:?}");
    };
    assert_eq!(
        slots,
        BTreeSet::from([
            SlotName::new("ci").expect("slot"),
            SlotName::new("later").expect("slot")
        ])
    );
    assert_eq!(parked.calls(), vec!["action:independent"]);

    let resumed = Arc::new(Script::default());
    let second = engine(&resumed, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ledger.recorded(),
    );
    let outcome = run(
        &second,
        &spec,
        json!({"answer": 1, "ci": {"ok": true}, "later": 2}),
    )
    .await
    .expect("the supplied execution completes");
    assert_eq!(resumed.calls(), vec!["action:read-ci", "action:after-ci"]);
    assert_eq!(step(&outcome, "independent").attempts, 1);
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("independent-ran", RequirementOutcome::Passed),
            ("ci-read", RequirementOutcome::Passed),
            ("later", RequirementOutcome::Passed),
        ])
    );
}

/// Before anything is dispatched, the engine reports exactly the tasks that
/// read a missing deferred input directly, each with its own missing slots
/// in task order: a step through its action or an attached requirement, a
/// step still behind an unfinished dependency, and a whole-Verifier
/// requirement. A task only downstream of a waiting one, and an unused
/// deferred slot, report nothing, and no waiting task is invoked.
///
/// # Panics
/// Panics when the reported snapshot differs, is reported more than once,
/// or a waiting task records an invocation.
#[tokio::test(start_paused = true)]
async fn input_waits_report_only_direct_consumers_before_dispatch() {
    let assert = |id: &str, path: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": "is_not_null"}});
    let spec = verifier(json!({
        "inputs": {
            "answer": {"type": "json"},
            "ci": {"type": "json", "deferred": true},
            "later": {"type": "json", "deferred": true},
            "unused": {"type": "json", "deferred": true}
        },
        "steps": [
            {"id": "independent", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "read-ci", "action": code_action(json!({"ci": "inputs.ci", "later": "inputs.later"}))},
            {"id": "checked", "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [assert("ci-green", "inputs.ci")]},
            {"id": "behind", "depends_on": ["independent"], "action": code_action(json!({"ci": "inputs.ci"}))},
            {"id": "after-ci", "action": code_action(json!({"r": "steps.read-ci.output"}))}
        ],
        "requirements": [assert("green", "inputs.ci"), assert("done", "steps.after-ci.output")]
    }));
    let ledger = Arc::new(Ledger::default());
    let script = Arc::new(Script::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let waiting = run(&engine, &spec, json!({"answer": 1})).await;
    assert!(
        matches!(waiting, Err(EngineError::Waiting { .. })),
        "{waiting:?}"
    );
    let wait = |task: &str, slots: &[&str]| InputWait {
        task_id: TaskId::new(task).expect("task id"),
        slots: slots
            .iter()
            .map(|slot| SlotName::new(*slot).expect("slot"))
            .collect(),
    };
    assert_eq!(
        *ledger.waits.lock().expect("ledger"),
        vec![vec![
            wait("behind", &["ci"]),
            wait("checked", &["ci"]),
            wait("green", &["ci"]),
            wait("read-ci", &["ci", "later"]),
        ]]
    );
    assert_eq!(ledger.attempts(), vec![("independent".to_owned(), 1, true)]);
}

/// A reached approval is recorded at once, while an independent step is
/// still running, so it can be decided before the execution parks.
///
/// # Panics
/// Panics when the hanging step finishes, or the occurrence is not
/// recorded while it runs.
#[tokio::test(start_paused = true)]
async fn a_reached_approval_is_recorded_while_independent_work_runs() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "independent", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "sign-off", "action": {"kind": "approval", "message": "Approve the release."}}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("independent", Behavior::Hang(Arc::new(Notify::new())))]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let recorded = async {
        while ledger.reached.lock().expect("ledger").is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::select! {
        outcome = run(&engine, &spec, json!({"answer": 1})) => {
            panic!("the hanging step never lets the run end: {outcome:?}");
        }
        () = recorded => {}
        () = tokio::time::sleep(Duration::from_secs(60)) => {
            panic!("the reached approval was not recorded while the step ran");
        }
    }
    assert_eq!(
        *ledger.reached.lock().expect("ledger"),
        vec![ApprovalOccurrence {
            step: TaskId::new("sign-off").expect("task id"),
            item: None,
            iteration: None,
            message: "Approve the release.".to_owned(),
        }]
    );
    assert_eq!(script.calls(), vec!["action:independent"]);
}

/// An approval occurrence without a decision holds only its step and that
/// step's dependents: an independent step runs, and once nothing else can
/// run the engine reports each undecided occurrence, one per fanout item.
/// Run again with decisions, the settled step is restored, each decided
/// occurrence outputs its receipt, a rejection is data rather than a
/// failure, and the standard `status equals approved` requirement passes
/// only the approved occurrence. A third run restores every decision.
///
/// # Panics
/// Panics when a waiting block runs, the occurrences differ, a settled
/// block replays, or a requirement judges the wrong decision.
#[tokio::test(start_paused = true)]
async fn approvals_hold_only_their_dependents_until_decided() {
    let approved = |id: &str, path: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": "equals", "expected": "approved"}});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "independent", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "sign-off", "action": {"kind": "approval", "message": "Approve the release."}},
            {"id": "per-region", "foreach": {"count": 2},
             "action": {"kind": "approval", "message": "Approve this region."}},
            {"id": "after", "action": code_action(json!({"r": "steps.sign-off.output"}))}
        ],
        "requirements": [
            approved("signed", "steps.sign-off.output.status"),
            approved("first-region", "steps.per-region.output[0].status"),
            approved("second-region", "steps.per-region.output[1].status")
        ]
    }));
    let ledger = Arc::new(Ledger::default());
    let parked = Arc::new(Script::default());
    let first = engine(&parked, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let waiting = run(&first, &spec, json!({"answer": 1})).await;
    let Err(EngineError::Waiting { inputs, approvals }) = waiting else {
        panic!("the execution waits: {waiting:?}");
    };
    assert!(inputs.is_empty());
    let occurrence = |step: &str, item: Option<u32>, message: &str| ApprovalOccurrence {
        step: TaskId::new(step).expect("task id"),
        item,
        iteration: None,
        message: message.to_owned(),
    };
    assert_eq!(
        approvals.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([
            occurrence("sign-off", None, "Approve the release."),
            occurrence("per-region", Some(0), "Approve this region."),
            occurrence("per-region", Some(1), "Approve this region."),
        ])
    );
    assert_eq!(parked.calls(), vec!["action:independent"]);

    let receipt = |status: ApprovalStatus| ApprovalReceipt {
        approval_id: wyrd_spec::ids::ApprovalId::new_v7(),
        status,
        actor_id: Some(wyrd_spec::auth::PrincipalId::new(uuid::Uuid::now_v7())),
        decided_at: Some(chrono::Utc::now()),
        reason: None,
    };
    let key = |step: &str, item: Option<u32>| (TaskId::new(step).expect("task id"), item, None);
    let decisions = Decisions::from([
        (key("sign-off", None), receipt(ApprovalStatus::Approved)),
        (
            key("per-region", Some(0)),
            receipt(ApprovalStatus::Approved),
        ),
        (
            key("per-region", Some(1)),
            receipt(ApprovalStatus::Rejected),
        ),
    ]);
    let resumed = Arc::new(Script::default());
    let second = engine(&resumed, InMemoryTraceSource::new(), 4)
        .with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        )
        .with_approvals(decisions);
    let outcome = run(&second, &spec, json!({"answer": 1}))
        .await
        .expect("the decided execution completes");
    assert_eq!(resumed.calls(), vec!["action:after"]);
    assert_eq!(step(&outcome, "independent").attempts, 1);
    assert_eq!(step(&outcome, "per-region").status, StepStatus::Succeeded);
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("signed", RequirementOutcome::Passed),
            ("first-region", RequirementOutcome::Passed),
            ("second-region", RequirementOutcome::Failed),
        ])
    );

    let replayed = Arc::new(Script::default());
    let third = engine(&replayed, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ledger.recorded(),
    );
    let again = run(&third, &spec, json!({"answer": 1}))
        .await
        .expect("a recovered run restores every decision");
    assert!(replayed.calls().is_empty(), "{:?}", replayed.calls());
    assert_eq!(outcomes(&again), outcomes(&outcome));
}
