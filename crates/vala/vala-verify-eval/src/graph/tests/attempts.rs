//! Retries, deadlines, capacity, Agent budgets and block timing.

use super::*;

/// An elapsed deadline refuses work that would complete without
/// suspending, such as an empty Verifier or one whose only requirement
/// lacks evidence, instead of publishing a verdict outside the budget.
///
/// # Panics
/// Panics when an elapsed-deadline execution returns a verdict.
#[tokio::test(start_paused = true)]
async fn elapsed_deadline_refuses_ready_work() {
    let script = Arc::new(Script::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let missing = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [{"id": "r", "statement": "r", "check": {"kind": "assert", "path": "inputs.answer", "operator": "is_not_null"}}]
    }));
    for spec in [verifier(json!({})), missing] {
        let result = engine
            .clone()
            .run(spec, BTreeMap::new(), Instant::now())
            .await;
        assert!(
            matches!(result, Err(EngineError::DeadlineExceeded)),
            "{result:?}"
        );
    }
}

/// Retryable failures spend the retry budget, terminal failures do not
/// retry, and attempts stay visible whether the step finally succeeds or
/// fails.
///
/// # Panics
/// Panics when an attempt count, status, or reason differs.
#[tokio::test(start_paused = true)]
async fn retries_spend_the_budget_and_keep_attempts_visible() {
    let retryable = || BlockError::Retryable {
        reason: "provider unavailable".to_owned(),
    };
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "recovers", "retries": 2, "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "exhausts", "retries": 1, "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "terminal", "retries": 3, "action": code_action(json!({"x": "inputs.answer"}))}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([
            (
                "recovers",
                Behavior::Attempts(vec![retryable(), retryable()], json!({"ok": true})),
            ),
            (
                "exhausts",
                Behavior::Attempts(vec![retryable(), retryable()], json!({})),
            ),
            (
                "terminal",
                Behavior::Attempts(
                    vec![BlockError::Terminal {
                        reason: "malformed output".to_owned(),
                    }],
                    json!({}),
                ),
            ),
        ]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let steps: BTreeMap<_, _> = outcome
        .steps
        .iter()
        .map(|s| (s.id.as_str(), (s.status, s.attempts, s.reason.clone())))
        .collect();
    assert_eq!(
        steps,
        BTreeMap::from([
            ("recovers", (StepStatus::Succeeded, 3, None)),
            (
                "exhausts",
                (
                    StepStatus::Failed,
                    2,
                    Some("provider unavailable".to_owned())
                )
            ),
            (
                "terminal",
                (StepStatus::Failed, 1, Some("malformed output".to_owned()))
            ),
        ])
    );
}

/// A step timeout ends and retries a hung attempt, the expired step fails
/// as `timed out` with its attempts, and an unrelated requirement still
/// finishes.
///
/// # Panics
/// Panics when the timed-out step or the unrelated requirement differs.
#[tokio::test(start_paused = true)]
async fn step_timeouts_fail_the_step_and_let_unrelated_work_finish() {
    let hung = Arc::new(Notify::new());
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "slow", "timeout_seconds": 5, "retries": 1, "action": code_action(json!({"x": "inputs.answer"})),
                   "requirements": [{"id": "slow-ok", "statement": "s", "check": {"kind": "assert", "path": "steps.slow.output", "operator": "is_not_null"}}]}],
        "requirements": [{"id": "unrelated", "statement": "u", "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1}}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("slow", Behavior::Hang(Arc::clone(&hung)))]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let slow = step(&outcome, "slow");
    assert_eq!(
        (slow.status, slow.attempts, slow.reason.as_deref()),
        (StepStatus::Failed, 2, Some("timed out"))
    );
    assert_eq!(slow.duration_ms, 10_000);
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("slow-ok", RequirementOutcome::Inconclusive),
            ("unrelated", RequirementOutcome::Passed)
        ])
    );
}

/// The execution deadline is an execution error, not a fabricated check
/// failure, and it cancels the running action.
///
/// # Panics
/// Panics when the deadline does not surface or the hung call is not dropped.
#[tokio::test(start_paused = true)]
async fn execution_deadline_cancels_running_work() {
    let dropped = Arc::new(Notify::new());
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "hung", "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("hung", Behavior::Hang(Arc::clone(&dropped)))]),
        ..Script::default()
    });
    let result = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &spec,
        json!({"answer": 1}),
    )
    .await;
    assert!(
        matches!(result, Err(EngineError::DeadlineExceeded)),
        "{result:?}"
    );
    tokio::time::timeout(Duration::from_secs(1), dropped.notified())
        .await
        .expect("the hung action is dropped on cancellation");
}

/// A block refused process capacity stops the whole execution busy: a busy
/// action spends none of its authored retries and leaves no step result,
/// and a busy check is never judged inconclusive. A retryable failure keeps
/// its authored retry.
///
/// # Panics
/// Panics when a busy block is retried, judged, or settled, or a retryable
/// failure loses its retry.
#[tokio::test(start_paused = true)]
async fn capacity_refusal_stops_the_execution_without_judging() {
    let busy = || BlockError::Busy {
        reason: "no worker".to_owned(),
    };
    let stepped = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "draft", "action": code_action(json!({"x": "inputs.answer"})), "retries": 2}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([(
            "draft",
            Behavior::Attempts(vec![busy(), busy(), busy()], json!({})),
        )]),
        ..Script::default()
    });
    let refused = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &stepped,
        json!({"answer": "a"}),
    )
    .await;
    assert!(
        matches!(refused, Err(EngineError::Busy(ref reason)) if reason == "no worker"),
        "{refused:?}"
    );
    assert_eq!(
        script.calls(),
        ["action:draft"],
        "a busy action is not retried"
    );

    let checked = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [{"id": "judged", "statement": "Judged", "check": code_check(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script {
        checks: HashMap::from([("judged", Err(busy()))]),
        ..Script::default()
    });
    let refused = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &checked,
        json!({"answer": "a"}),
    )
    .await;
    assert!(
        matches!(refused, Err(EngineError::Busy(_))),
        "a busy check is not judged: {refused:?}"
    );

    let script = Arc::new(Script {
        actions: HashMap::from([(
            "draft",
            Behavior::Attempts(
                vec![BlockError::Retryable {
                    reason: "provider".to_owned(),
                }],
                json!({}),
            ),
        )]),
        ..Script::default()
    });
    let retried = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &stepped,
        json!({"answer": "a"}),
    )
    .await
    .expect("a retryable failure keeps its retry");
    assert_eq!(script.calls(), ["action:draft", "action:draft"]);
    assert_eq!(step(&retried, "draft").attempts, 2);
}

/// A tool-call spend survives its attempt: each request reports its count
/// while the attempt runs, the reclaimed attempt after a refusal resumes
/// from the two requests the refused one spent and is admitted only the
/// remaining three of five, spending no retry, an attempt interrupted after
/// recording three leaves the next attempt two, and a fresh invocation gets
/// all five.
///
/// # Panics
/// Panics when a spend is not reported, a resumed allowance admits other
/// than its remaining requests, or the refusal spends a retry.
#[tokio::test]
async fn refused_attempts_keep_their_tool_spend() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "draft", "retries": 1, "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let spends = || {
        Arc::new(Script {
            actions: HashMap::from([("draft", Behavior::Spends { first: 2, limit: 5 })]),
            ..Script::default()
        })
    };
    let ledger = Arc::new(Ledger::default());
    let refused = engine(&spends(), InMemoryTraceSource::new(), 1).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    assert!(matches!(
        run(&refused, &spec, json!({"answer": 1})).await,
        Err(EngineError::Busy(_))
    ));
    let first = Producer::plain(&TaskId::new("draft").expect("task"), 1);
    assert_eq!(
        ledger.spends.lock().expect("ledger").get(&first),
        Some(&2),
        "each request reports its count while the attempt runs"
    );

    let reclaimed = |state: &ExecutionState| {
        let script = spends();
        // The reclaim's script starts past its refused first attempt.
        script
            .attempts
            .lock()
            .expect("attempts")
            .insert("draft".to_owned(), 1);
        engine(&script, InMemoryTraceSource::new(), 1)
            .with_checkpoints(Arc::clone(&ledger) as Arc<dyn Checkpoints>, state)
    };
    let resumed = run(&reclaimed(&ledger.recorded()), &spec, json!({"answer": 1}))
        .await
        .expect("outcome");
    let draft = step(&resumed, "draft");
    assert_eq!(
        (draft.output.clone(), draft.attempts),
        (Some(json!(3)), 1),
        "the retry resumes from two spent and spends no retry"
    );

    let interrupted = ExecutionState {
        invocations: vec![InvocationRecord {
            sequence: 1,
            producer: first,
            settlement: None,
            tool_calls_spent: 3,
            released: false,
        }],
        ..ExecutionState::default()
    };
    let recovered = run(&reclaimed(&interrupted), &spec, json!({"answer": 1}))
        .await
        .expect("outcome");
    assert_eq!(
        step(&recovered, "draft").output,
        Some(json!(2)),
        "the retry after an interruption resumes from the recorded three"
    );

    let fresh = run(
        &reclaimed(&ExecutionState::default()),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    assert_eq!(step(&fresh, "draft").output, Some(json!(5)));
}

/// A capacity refusal defers the execution without throwing away work
/// already dispatched: a fanout sibling and an unrelated step that were
/// running settle and are recorded before the refusal returns, the refused
/// attempt is forgotten, and the reclaimed execution runs only the refused
/// item, without spending the step's single attempt on the siblings.
///
/// # Panics
/// Panics when the refusal drops running work, a settled block runs again,
/// or the reclaimed step fails.
#[tokio::test(start_paused = true)]
async fn capacity_refusal_lets_dispatched_work_settle() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "map", "foreach": {"count": 2}, "action": code_action(json!({}))},
            {"id": "other", "action": code_action(json!({"x": "inputs.answer"}))}
        ]
    }));
    let script = |busy: Vec<u32>| {
        Arc::new(Script {
            actions: HashMap::from([
                (
                    "map",
                    Behavior::Echo {
                        delays: vec![5],
                        fail: Vec::new(),
                        busy,
                    },
                ),
                ("other", echo(&[5])),
            ]),
            ..Script::default()
        })
    };
    let refused = script(vec![1]);
    let ledger = Arc::new(Ledger::default());
    let outcome = run(
        &engine(&refused, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await;
    assert!(matches!(outcome, Err(EngineError::Busy(_))), "{outcome:?}");
    assert_eq!(
        ledger.attempts(),
        [("map".to_owned(), 1, true), ("other".to_owned(), 1, true)],
        "running work settles and the refused attempt is forgotten"
    );

    let reclaimed = script(Vec::new());
    let outcome = run(
        &engine(&reclaimed, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("the reclaimed execution runs");
    assert_eq!(reclaimed.calls(), ["action:map[1]", "done:map[1]"]);
    assert_eq!(step(&outcome, "map").status, StepStatus::Succeeded);
    assert_eq!(step(&outcome, "other").status, StepStatus::Succeeded);
}

/// Every action attempt and check is timed into the block histogram under
/// its block and kind: a judged assertion and a succeeded action record
/// `ok`, and a check whose executor failed records `error`.
///
/// # Panics
/// Panics when the outcome fails or the rendered exposition lacks a series.
#[tokio::test(start_paused = true)]
async fn every_block_is_timed_by_block_kind_and_outcome() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [
            {"id": "yes", "statement": "Answered yes", "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": "yes"}},
            {"id": "coded", "statement": "Code judged", "check": code_check(json!({"x": "inputs.answer"}))}
        ],
        "steps": [{"id": "work", "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script::default());
    run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": "yes"}),
    )
    .await
    .expect("outcome");
    let text = handle.render();
    for series in [
        r#"block="check",kind="assert",outcome="ok""#,
        r#"block="check",kind="code",outcome="error""#,
        r#"block="action",kind="code",outcome="ok""#,
    ] {
        assert!(
            text.contains(&format!(
                "wyrd_verification_block_duration_seconds_count{{{series}}} 1"
            )),
            "{series}: {text}"
        );
    }
}

/// The execution's block clock records one interval per action attempt and
/// check, so the host can subtract the Verifier's own time from the whole
/// execution.
///
/// # Panics
/// Panics when the outcome fails or the clock holds another count.
#[tokio::test(start_paused = true)]
async fn block_clock_records_every_block_once() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [
            {"id": "yes", "statement": "Answered yes", "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": "yes"}}
        ],
        "steps": [{"id": "work", "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script::default());
    let clock = BlockClock::default();
    run(
        &engine(&script, InMemoryTraceSource::new(), 4).with_clock(clock.clone()),
        &spec,
        json!({"answer": "yes"}),
    )
    .await
    .expect("outcome");
    let intervals = clock.intervals();
    assert_eq!(intervals.len(), 2, "one action and one check");
    assert!(intervals.iter().all(|(start, end)| start <= end));
}

/// An unavailable exact definition stops the whole execution: the action is
/// not retried or settled, and the check is never judged inconclusive.
///
/// # Panics
/// Panics when an unavailable block is retried, judged, or settled.
#[tokio::test(start_paused = true)]
async fn unavailable_definition_stops_the_execution_without_judging() {
    let gone = || BlockError::Unavailable {
        reason: "agent/reviewer@1 is unavailable".to_owned(),
    };
    let stepped = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "draft", "action": code_action(json!({"x": "inputs.answer"})), "retries": 2}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("draft", Behavior::Attempts(vec![gone(), gone()], json!({})))]),
        ..Script::default()
    });
    let refused = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &stepped,
        json!({"answer": "a"}),
    )
    .await;
    assert!(
        matches!(refused, Err(EngineError::DefinitionUnavailable(ref reason)) if reason.contains("agent/reviewer@1")),
        "{refused:?}"
    );
    assert_eq!(script.calls(), ["action:draft"], "it is not retried");

    let checked = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [{"id": "judged", "statement": "Judged", "check": code_check(json!({"x": "inputs.answer"}))}]
    }));
    let script = Arc::new(Script {
        checks: HashMap::from([("judged", Err(gone()))]),
        ..Script::default()
    });
    let refused = run(
        &engine(&script, InMemoryTraceSource::new(), 1),
        &checked,
        json!({"answer": "a"}),
    )
    .await;
    assert!(
        matches!(refused, Err(EngineError::DefinitionUnavailable(_))),
        "it is not judged: {refused:?}"
    );
}

/// `limits.concurrency` and `foreach.concurrency` only lower the engine's
/// bound, and fanout never multiplies it: two blocks that must run together
/// finish only when every bound reaching them admits both.
///
/// # Panics
/// Panics when a bound admits more blocks than it allows, or a wide enough
/// bound does not let them overlap.
#[tokio::test(start_paused = true)]
async fn run_and_fanout_bounds_only_lower_engine_capacity() {
    let pair = |limits: Value| {
        verifier(json!({
            "inputs": {"answer": {"type": "json"}},
            "limits": limits,
            "steps": [
                {"id": "a", "action": code_action(json!({"x": "inputs.answer"}))},
                {"id": "b", "action": code_action(json!({"x": "inputs.answer"}))}
            ]
        }))
    };
    let swept = |foreach: Value| {
        verifier(json!({
            "inputs": {"answer": {"type": "json"}},
            "steps": [{"id": "a", "foreach": foreach, "action": code_action(json!({"x": "inputs.answer"}))}]
        }))
    };
    let together = |steps: &[&'static str]| {
        let barrier = Arc::new(Barrier::new(2));
        Arc::new(Script {
            actions: steps
                .iter()
                .map(|id| (*id, Behavior::Together(Arc::clone(&barrier), json!({}))))
                .collect(),
            ..Script::default()
        })
    };
    let cases = [
        (pair(json!({"concurrency": 2})), &["a", "b"][..], 4, true),
        (pair(json!({"concurrency": 1})), &["a", "b"][..], 4, false),
        (pair(json!({"concurrency": 4})), &["a", "b"][..], 1, false),
        (swept(json!({"count": 2})), &["a"][..], 4, true),
        (
            swept(json!({"count": 2, "concurrency": 1})),
            &["a"][..],
            4,
            false,
        ),
        (
            swept(json!({"count": 2, "concurrency": 2})),
            &["a"][..],
            1,
            false,
        ),
    ];
    for (spec, steps, capacity, overlaps) in cases {
        let script = together(steps);
        let outcome = run(
            &engine(&script, InMemoryTraceSource::new(), capacity),
            &spec,
            json!({"answer": 1}),
        )
        .await;
        assert_eq!(
            outcome.is_ok(),
            overlaps,
            "{:?} with capacity {capacity}: {outcome:?}",
            spec.limits
        );
        if !overlaps {
            assert!(
                matches!(outcome, Err(EngineError::DeadlineExceeded)),
                "{outcome:?}"
            );
        }
    }
}

/// A block waiting on its own run's `limits.concurrency` holds no shared
/// engine permit: while run X's `a` holds X's only permit, X's `b` waits
/// without taking the engine's second permit, so run Y's `c` can run
/// beside `a`.
///
/// # Panics
/// Panics when either run does not finish because a waiting block held the
/// shared permit.
#[tokio::test(start_paused = true)]
async fn waiting_blocks_release_unrelated_permits() {
    let x = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"concurrency": 1},
        "steps": [
            {"id": "a", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "b", "action": code_action(json!({"x": "inputs.answer"}))}
        ]
    }));
    let y = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "c", "action": code_action(json!({"x": "inputs.answer"}))}]
    }));
    let barrier = Arc::new(Barrier::new(2));
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("a", Behavior::Together(Arc::clone(&barrier), json!({}))),
            ("c", Behavior::Together(barrier, json!({}))),
        ]),
        ..Script::default()
    });
    let engine = engine(&script, InMemoryTraceSource::new(), 2);
    let (x, y) = tokio::join!(
        run(&engine, &x, json!({"answer": 1})),
        run(&engine, &y, json!({"answer": 1}))
    );
    assert!(x.is_ok() && y.is_ok(), "{x:?} {y:?}");
    let calls = script.calls();
    assert!(at(&calls, "action:a") < at(&calls, "action:b"), "{calls:?}");
}

/// A check waiting for capacity spends nothing: while a code check holds
/// the run's only permit, the Agent check beside it is neither recorded nor
/// called, so after an interruption the reclaimed execution still has the
/// one Agent invocation to judge it. The interrupted code check, which was
/// dispatched, stays recorded.
///
/// # Panics
/// Panics when the waiting check is recorded or called before it is
/// admitted, or the reclaimed execution cannot judge it.
#[tokio::test(start_paused = true)]
async fn waiting_checks_spend_only_after_admission() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"concurrency": 1, "max_agent_invocations": 1},
        "requirements": [
            {"id": "slow", "statement": "slow", "check": code_check(json!({"x": "inputs.answer"}))},
            {"id": "judged", "statement": "judged", "check": answer_agent()}
        ]
    }));
    let passed = || {
        Ok(verdict(
            VerificationVerdict::Passed,
            json!([{"slot": "answer", "locator": {"json_pointer": "/text"}}]),
        ))
    };
    let stalled = Arc::new(Script {
        checks: HashMap::from([("slow", passed()), ("judged", passed())]),
        held: HashMap::from([("slow", Arc::new(Notify::new()))]),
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
    assert_eq!(
        stalled.calls(),
        ["check:slow"],
        "the waiting check is not called"
    );
    assert_eq!(
        ledger.attempts(),
        [("slow".to_owned(), 1, false)],
        "only the dispatched check is recorded"
    );

    let recovered = Arc::new(Script {
        checks: HashMap::from([("slow", passed()), ("judged", passed())]),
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
    assert_eq!(recovered.calls(), ["check:slow", "check:judged"]);
    let judged = requirement(&outcome, "judged");
    assert_eq!(judged.outcome, RequirementOutcome::Passed, "{judged:?}");
    assert_eq!(
        ledger.attempts(),
        [
            ("judged".to_owned(), 1, true),
            ("slow".to_owned(), 1, false),
            ("slow".to_owned(), 2, true)
        ],
        "the interrupted check keeps its attempt"
    );
}

/// A capacity refusal from one step check defers the execution only after
/// the step's other dispatched check settles: the running Agent check's
/// settlement is recorded before the refusal returns, the refused check's
/// attempt is forgotten, and the reclaimed execution calls only the refused
/// check, without spending the one Agent invocation again.
///
/// # Panics
/// Panics when the refusal returns while the sibling still runs, drops its
/// settlement, or recovery calls the settled check again.
#[tokio::test(start_paused = true)]
async fn capacity_refusal_lets_dispatched_checks_settle() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"max_agent_invocations": 1},
        "steps": [{
            "id": "work",
            "action": code_action(json!({"x": "inputs.answer"})),
            "requirements": [
                {"id": "running", "statement": "running", "check": answer_agent()},
                {"id": "refused", "statement": "refused", "check": code_check(json!({"x": "inputs.answer"}))}
            ]
        }]
    }));
    let passed = || {
        Ok(verdict(
            VerificationVerdict::Passed,
            json!([{"slot": "answer", "locator": {"json_pointer": "/text"}}]),
        ))
    };
    let release = Arc::new(Notify::new());
    let refusing = Arc::new(Script {
        checks: HashMap::from([
            ("running", passed()),
            (
                "refused",
                Err(BlockError::Busy {
                    reason: "no worker".to_owned(),
                }),
            ),
        ]),
        held: HashMap::from([("running", Arc::clone(&release))]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let engine_under_test = engine(&refusing, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    let refusal = run(&engine_under_test, &spec, json!({"answer": {"text": "a"}}));
    tokio::pin!(refusal);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), &mut refusal)
            .await
            .is_err(),
        "the refusal waits for the running check"
    );
    assert_eq!(
        refusing.calls(),
        ["action:work", "check:running", "check:refused"]
    );
    release.notify_one();
    let refused = refusal.await;
    assert!(matches!(refused, Err(EngineError::Busy(_))), "{refused:?}");
    assert_eq!(
        ledger.attempts(),
        [
            ("running".to_owned(), 1, true),
            ("work".to_owned(), 1, true)
        ],
        "the running check settles and the refused attempt is forgotten"
    );

    let recovered = Arc::new(Script {
        checks: HashMap::from([("running", passed()), ("refused", passed())]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": {"text": "a"}}),
    )
    .await
    .expect("outcome");
    assert_eq!(recovered.calls(), ["check:refused"]);
    for id in ["running", "refused"] {
        let judged = requirement(&outcome, id);
        assert_eq!(judged.outcome, RequirementOutcome::Passed, "{judged:?}");
    }
}

/// A resumed execution keeps the Agent invocations it spent before waiting:
/// with one invocation, the step run before the park spends it, and once
/// the deferred input arrives the Agent step reading it is refused for a
/// spent budget instead of called.
///
/// # Panics
/// Panics when the execution does not wait, or the resume replenishes the
/// budget and calls the second Agent step.
#[tokio::test(start_paused = true)]
async fn a_resumed_execution_keeps_its_spent_agent_budget() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "ci": {"type": "json", "deferred": true}},
        "limits": {"max_agent_invocations": 1},
        "steps": [
            {"id": "first", "action": answer_agent()},
            {"id": "read-ci", "action": reader_agent(json!({"/inputs/ci.json": "inputs.ci"}))}
        ]
    }));
    let ledger = Arc::new(Ledger::default());
    let parked = Arc::new(Script::default());
    let waiting = run(
        &engine(&parked, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await;
    assert!(
        matches!(waiting, Err(EngineError::Waiting { .. })),
        "{waiting:?}"
    );
    assert_eq!(parked.calls(), ["action:first"]);

    let resumed = Arc::new(Script::default());
    let outcome = run(
        &engine(&resumed, InMemoryTraceSource::new(), 4).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": 1, "ci": {"ok": true}}),
    )
    .await
    .expect("the resumed execution completes");
    assert!(resumed.calls().is_empty(), "{:?}", resumed.calls());
    let read = step(&outcome, "read-ci");
    assert_eq!(
        (read.status, read.reason.as_deref()),
        (StepStatus::Failed, Some(BUDGET_SPENT))
    );
}

/// `limits.max_agent_invocations` counts every Agent action and check
/// attempt, retries included: once spent, a later Agent action fails and an
/// Agent check is inconclusive without being called, while code blocks still
/// run. An Agent check spends the budget like an action. A reclaimed
/// execution counts the attempts it already recorded, so recovery never
/// replenishes the budget.
///
/// # Panics
/// Panics when a spent budget dispatches an Agent block, a code block is
/// refused, or recovery replenishes the budget.
#[tokio::test(start_paused = true)]
async fn agent_budget_counts_retries_and_is_never_replenished() {
    let retryable = || BlockError::Retryable {
        reason: "provider unavailable".to_owned(),
    };
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"max_agent_invocations": 3},
        "steps": [
            {"id": "first", "retries": 2, "action": answer_agent()},
            {"id": "second", "depends_on": ["first"], "action": answer_agent()},
            {"id": "plain", "depends_on": ["first"], "action": code_action(json!({"x": "inputs.answer"}))}
        ],
        "requirements": [
            {"id": "judged", "statement": "judged", "check": answer_agent()},
            {"id": "coded", "statement": "coded", "check": {"kind": "assert", "path": "steps.plain.status", "operator": "equals", "expected": "succeeded"}}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([(
            "first",
            Behavior::Attempts(vec![retryable(), retryable()], json!({})),
        )]),
        checks: HashMap::from([(
            "judged",
            Ok(verdict(VerificationVerdict::Passed, json!([]))),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = script.calls();
    assert_eq!(
        calls.iter().filter(|call| *call == "action:first").count(),
        3
    );
    assert!(!calls.contains(&"action:second".to_owned()), "{calls:?}");
    assert!(!calls.contains(&"check:judged".to_owned()), "{calls:?}");
    assert!(calls.contains(&"action:plain".to_owned()), "{calls:?}");
    let second = step(&outcome, "second");
    assert_eq!(
        (second.status, second.attempts, second.reason.as_deref()),
        (StepStatus::Failed, 0, Some(BUDGET_SPENT))
    );
    let judged = requirement(&outcome, "judged");
    assert_eq!(
        (judged.outcome, judged.reason.as_str()),
        (RequirementOutcome::Inconclusive, BUDGET_SPENT)
    );
    let coded = requirement(&outcome, "coded");
    assert_eq!(coded.outcome, RequirementOutcome::Passed, "{coded:?}");

    let checked = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"max_agent_invocations": 2},
        "steps": [
            {"id": "one", "action": answer_agent(),
             "requirements": [{"id": "reviewed", "statement": "reviewed", "check": answer_agent()}]},
            {"id": "two", "depends_on": ["one"], "action": answer_agent()}
        ]
    }));
    let script = Arc::new(Script {
        checks: HashMap::from([(
            "reviewed",
            Ok(verdict(VerificationVerdict::Passed, json!([]))),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &checked,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = script.calls();
    assert!(calls.contains(&"check:reviewed".to_owned()), "{calls:?}");
    assert!(
        !calls.contains(&"action:two".to_owned()),
        "a check spends the budget: {calls:?}"
    );
    let two = step(&outcome, "two");
    assert_eq!(
        (two.status, two.attempts, two.reason.as_deref()),
        (StepStatus::Failed, 0, Some(BUDGET_SPENT))
    );

    let resumable = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "limits": {"max_agent_invocations": 2},
        "steps": [{"id": "first", "retries": 3, "action": answer_agent()}]
    }));
    let hung = Arc::new(Notify::new());
    let crashed = Arc::new(Script {
        actions: HashMap::from([("first", Behavior::Hang(hung))]),
        ..Script::default()
    });
    let ledger = Arc::new(Ledger::default());
    let interrupted = engine(&crashed, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    assert!(matches!(
        run(&interrupted, &resumable, json!({"answer": 1})).await,
        Err(EngineError::DeadlineExceeded)
    ));
    let recovered = Arc::new(Script {
        actions: HashMap::from([("first", Behavior::Attempts(vec![retryable()], json!({})))]),
        ..Script::default()
    });
    let resumed = engine(&recovered, InMemoryTraceSource::new(), 4).with_checkpoints(
        Arc::clone(&ledger) as Arc<dyn Checkpoints>,
        &ledger.recorded(),
    );
    let outcome = run(&resumed, &resumable, json!({"answer": 1}))
        .await
        .expect("outcome");
    assert_eq!(recovered.calls(), ["action:first"]);
    let first = step(&outcome, "first");
    assert_eq!(
        (first.status, first.attempts, first.reason.as_deref()),
        (StepStatus::Failed, 2, Some(BUDGET_SPENT))
    );
}
