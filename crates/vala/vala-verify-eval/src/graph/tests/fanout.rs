//! Fanout order, repeats and the memory their outputs hold.

use super::*;

/// An `items` fanout freezes its whole array before dispatch, keeps
/// duplicates at distinct indices, judges each item's requirements, and
/// returns the outputs in item order whatever order they finish in. An
/// empty array succeeds with `[]` and no call; a non-array or an array over
/// `max_items` fails without a call; a failed item fails the step without a
/// partial aggregate. A `count` fanout retries an item as more attempts of
/// that item, not as more items. Recovery expands the recorded items, not a
/// re-resolved array.
///
/// # Panics
/// Panics when an expansion, order, call, status, or record differs.
#[tokio::test(start_paused = true)]
async fn array_fanout_freezes_and_orders_items() {
    let fanout = |items: &str, max: u32| json!({"items": items, "max_items": max});
    let spec = verifier(json!({
        "inputs": {"doc": {"type": "json"}, "answer": {"type": "json"}},
        "steps": [
            {"id": "map", "foreach": fanout("inputs.doc.sections", 5),
             "action": code_action(json!({"s": "item", "i": "item_index"})),
             "requirements": [{"id": "per", "statement": "each item ran",
                 "check": {"kind": "assert", "path": "steps.map.output.i", "operator": "greater_than_or_equals", "expected": 0}}]},
            {"id": "empty", "foreach": fanout("inputs.doc.none", 5),
             "action": code_action(json!({"s": "item"}))},
            {"id": "wide", "foreach": fanout("inputs.doc.sections", 2),
             "action": code_action(json!({"s": "item"}))},
            {"id": "scalar", "foreach": fanout("inputs.answer", 5),
             "action": code_action(json!({"s": "item"}))},
            {"id": "partial", "foreach": fanout("inputs.doc.sections", 5),
             "action": code_action(json!({"s": "item"}))},
            {"id": "sweep", "retries": 1, "foreach": {"count": 2}, "action": code_action(json!({}))},
            {"id": "counted", "foreach": {"count": 2}, "action": code_action(json!({}))}
        ],
        "requirements": [{"id": "empty-covers", "statement": "the empty fanout covered something",
            "check": {"kind": "assert", "each": "steps.empty.output[*]", "operator": "is_not_null"}}]
    }));
    let script = || {
        Arc::new(Script {
            actions: HashMap::from([
                ("map", echo(&[3, 2, 1])),
                ("counted", echo(&[])),
                (
                    "partial",
                    Behavior::Echo {
                        delays: Vec::new(),
                        fail: vec![1],
                        busy: Vec::new(),
                    },
                ),
                (
                    "sweep",
                    Behavior::Attempts(
                        vec![BlockError::Retryable {
                            reason: "flaky".to_owned(),
                        }],
                        json!("ok"),
                    ),
                ),
            ]),
            ..Script::default()
        })
    };
    let first = script();
    let ledger = Arc::new(Ledger::default());
    let outcome = run(
        &engine(&first, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"doc": {"sections": ["b", "a", "a"], "none": []}, "answer": 3}),
    )
    .await
    .expect("outcome");
    let calls = first.calls();
    assert_eq!(
        step(&outcome, "map").output,
        Some(json!([{"s": "b", "i": 0}, {"s": "a", "i": 1}, {"s": "a", "i": 2}]))
    );
    assert!(
        at(&calls, "done:map[2]") < at(&calls, "done:map[0]"),
        "{calls:?}"
    );
    assert_eq!(
        outcome
            .requirements
            .iter()
            .filter(|result| result.result.id.as_str() == "per")
            .map(|result| (result.result.item_index, result.result.outcome))
            .collect::<Vec<_>>(),
        (0..3)
            .map(|item| (Some(item), RequirementOutcome::Passed))
            .collect::<Vec<_>>()
    );
    let empty = step(&outcome, "empty");
    assert_eq!(
        (empty.status, empty.output.clone()),
        (StepStatus::Succeeded, Some(json!([])))
    );
    assert_eq!(
        outcome
            .requirements
            .iter()
            .find(|result| result.result.id.as_str() == "empty-covers")
            .map(|result| result.result.outcome),
        Some(RequirementOutcome::Inconclusive),
        "an empty fanout alone passes no requirement"
    );
    assert_eq!(
        step(&outcome, "counted").output,
        Some(json!([{}, {}])),
        "count items receive no injected inputs"
    );
    assert!(
        ["action:counted[0]", "action:counted[1]"]
            .iter()
            .all(|call| calls.iter().filter(|seen| seen == call).count() == 1),
        "{calls:?}"
    );
    for (refused, reason) in [
        ("wide", "more than max_items 2"),
        ("scalar", "is not an array"),
    ] {
        let refused_step = step(&outcome, refused);
        assert_eq!(refused_step.status, StepStatus::Failed, "{refused}");
        assert!(
            refused_step
                .reason
                .as_deref()
                .is_some_and(|text| text.contains(reason)),
            "{refused_step:?}"
        );
    }
    for unrun in ["empty", "wide", "scalar"] {
        assert!(
            !calls
                .iter()
                .any(|call| call.starts_with(&format!("action:{unrun}"))),
            "{unrun}: {calls:?}"
        );
    }
    let partial = step(&outcome, "partial");
    assert_eq!(
        (partial.status, partial.output.clone()),
        (StepStatus::Failed, None)
    );
    assert!(
        partial
            .reason
            .as_deref()
            .is_some_and(|text| text.starts_with("item 1:")),
        "{partial:?}"
    );
    let items: BTreeMap<_, _> = ledger
        .recorded()
        .invocations
        .iter()
        .filter(|record| record.producer.step_id.as_str() == "partial")
        .filter_map(|record| match record.settlement.as_ref()? {
            InvocationSettlement::Action { result, .. } => {
                Some((record.producer.item_index, result.status))
            }
            InvocationSettlement::Requirement { .. } => None,
        })
        .collect();
    assert_eq!(
        items,
        BTreeMap::from([
            (Some(0), StepStatus::Succeeded),
            (Some(1), StepStatus::Failed),
            (Some(2), StepStatus::Succeeded),
        ]),
        "every item keeps its own status"
    );
    let sweep = step(&outcome, "sweep");
    assert_eq!(
        (sweep.status, sweep.output.clone(), sweep.attempts),
        (StepStatus::Succeeded, Some(json!(["ok", "ok"])), 4)
    );
    for item in ["action:sweep[0]", "action:sweep[1]"] {
        assert_eq!(
            calls.iter().filter(|call| *call == item).count(),
            2,
            "{calls:?}"
        );
    }
    assert!(!calls.iter().any(|call| call.starts_with("action:sweep[2]")));
    let frozen = ControlRecord::Items {
        step: TaskId::new("map").expect("task"),
        items: vec![json!("b"), json!("a"), json!("a")],
    };
    let recorded = ledger.recorded();
    assert!(
        recorded.controls.contains(&frozen),
        "{:?}",
        recorded.controls
    );

    let recovered = script();
    let controls_only = ExecutionState {
        controls: recorded.controls,
        ..ExecutionState::default()
    };
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &controls_only,
        ),
        &spec,
        json!({"doc": {"sections": ["z"], "none": []}, "answer": 3}),
    )
    .await
    .expect("recovered outcome");
    assert_eq!(
        step(&outcome, "map").output,
        Some(json!([{"s": "b", "i": 0}, {"s": "a", "i": 1}, {"s": "a", "i": 2}]))
    );

    let refused = script();
    let oversized = ExecutionState {
        controls: vec![ControlRecord::Items {
            step: TaskId::new("map").expect("task"),
            items: (0..6).map(|item| json!(item)).collect(),
        }],
        ..ExecutionState::default()
    };
    let outcome = run(
        &engine(&refused, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &oversized,
        ),
        &spec,
        json!({"doc": {"sections": ["z"], "none": []}, "answer": 3}),
    )
    .await
    .expect("refused outcome");
    assert_eq!(step(&outcome, "map").status, StepStatus::Failed);
    assert!(
        !refused
            .calls()
            .iter()
            .any(|call| call.starts_with("action:map")),
        "recorded items beyond the bound dispatch nothing: {:?}",
        refused.calls()
    );
}

/// A repeat runs one iteration at a time, exposing the zero-based index
/// and the previous output (`null` first), judges each iteration's
/// requirements before `until`, and stops when `until` holds; consumers read
/// the final output. Exhausting `max_iterations` or an unevaluable `until`
/// fails the step. Composed with fanout, each item repeats independently and
/// the outputs keep item order.
///
/// # Panics
/// Panics when an iteration, order, output, or status differs.
#[tokio::test(start_paused = true)]
async fn repeat_refines_one_iteration_at_a_time() {
    let until = |path: &str, expected: Value| json!({"path": path, "operator": "greater_than_or_equals", "expected": expected});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "refine", "repeat": {"max_iterations": 4, "until": until("iteration.output.n", json!(2))},
             "action": code_action(json!({"n": "iteration.index", "prev": "iteration.previous"})),
             "requirements": [{"id": "seen", "statement": "each iteration ran",
                 "check": {"kind": "assert", "path": "steps.refine.output.n", "operator": "greater_than_or_equals", "expected": 0}},
                 {"id": "judged", "statement": "each iteration was judged",
                 "check": code_check(json!({"n": "steps.refine.output.n"}))}]},
            {"id": "exhaust", "repeat": {"max_iterations": 2, "until": until("iteration.output.n", json!(5))},
             "action": code_action(json!({"n": "iteration.index"}))},
            {"id": "broken", "repeat": {"max_iterations": 3, "until": {"path": "iteration.output.n", "operator": "greater_than_or_equals", "expected": "high"}},
             "action": code_action(json!({"n": "iteration.index"}))},
            {"id": "grid", "foreach": {"count": 2},
             "repeat": {"max_iterations": 3, "until": until("iteration.output.n", json!(1))},
             "action": code_action(json!({"n": "iteration.index", "i": "item_index"}))},
            {"id": "reader", "action": code_action(json!({"x": "steps.refine.output.n"}))}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("refine", echo(&[1])),
            ("exhaust", echo(&[])),
            ("broken", echo(&[])),
            ("grid", echo(&[1, 2])),
            ("reader", echo(&[])),
        ]),
        checks: HashMap::from([(
            "judged",
            Ok(verdict(VerificationVerdict::Passed, json!([]))),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 8),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = script.calls();
    assert_eq!(
        step(&outcome, "refine").output,
        Some(json!({"n": 2, "prev": {"n": 1, "prev": {"n": 0, "prev": null}}}))
    );
    assert!(
        at(&calls, "done:refine#0") < at(&calls, "action:refine#1"),
        "{calls:?}"
    );
    assert!(
        at(&calls, "done:refine#1") < at(&calls, "action:refine#2"),
        "{calls:?}"
    );
    assert!(!calls.contains(&"action:refine#3".to_owned()), "{calls:?}");
    for iteration in 0..2 {
        assert!(
            at(&calls, &format!("check:judged#{iteration}"))
                < at(&calls, &format!("action:refine#{}", iteration + 1)),
            "an iteration's requirements settle before the next starts: {calls:?}"
        );
    }
    assert!(
        calls.contains(&"check:judged#2".to_owned()),
        "the stopping iteration's requirements settle before until stops it: {calls:?}"
    );
    assert_eq!(
        outcome
            .requirements
            .iter()
            .filter(|result| result.result.id.as_str() == "seen")
            .map(|result| result.result.iteration_index)
            .collect::<Vec<_>>(),
        vec![Some(0), Some(1), Some(2)]
    );
    assert_eq!(step(&outcome, "reader").output, Some(json!({"x": 2})));
    for (failed, reason) in [
        ("exhaust", "max_iterations 2"),
        ("broken", "cannot be evaluated"),
    ] {
        let failed_step = step(&outcome, failed);
        assert_eq!(
            (failed_step.status, failed_step.output.clone()),
            (StepStatus::Failed, None)
        );
        assert!(
            failed_step
                .reason
                .as_deref()
                .is_some_and(|text| text.contains(reason)),
            "{failed_step:?}"
        );
    }
    assert!(!calls.contains(&"action:broken#1".to_owned()), "{calls:?}");
    assert_eq!(
        step(&outcome, "grid").output,
        Some(json!([{"n": 1, "i": 0}, {"n": 1, "i": 1}]))
    );
    for item in 0..2 {
        assert!(
            at(&calls, &format!("done:grid[{item}]#0"))
                < at(&calls, &format!("action:grid[{item}]#1")),
            "{calls:?}"
        );
    }
}

/// A step's memory moves into the completed report. Dropping a waiting
/// execution or refusing its checkpoint copy releases the original.
///
/// # Panics
/// Panics if a live value loses its charge, refusal is misclassified, or
/// any completion path leaves bytes behind.
#[tokio::test(start_paused = true)]
async fn action_memory_survives_settlement_and_returns_on_cancellation_or_refusal() {
    let ledger = wyrd_runtime::resources::ByteLedger::new(128);
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("a", Behavior::Charged(ledger.clone())),
            ("b", Behavior::Hang(Arc::new(Notify::new()))),
        ]),
        ..Script::default()
    });
    let first = json!({"id":"a","action":code_action(json!({"x":"inputs.answer"}))});
    let mut definition = json!({
        "inputs":{"answer":{"type":"json"}},
        "steps":[first],
        "requirements":[{"id":"ok","statement":"Present","check":{"kind":"assert","path":"steps.a.output","operator":"is_not_null"}}]
    });
    let spec = verifier(definition.clone());
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let inputs = json!({"answer":1});
    let report = run(&engine, &spec, inputs.clone())
        .await
        .expect("completed");
    assert_eq!(step(&report, "a").output, Some(json!("x".repeat(128))));
    assert_eq!(ledger.used(), 128);
    drop(report);
    assert_eq!(ledger.used(), 0);

    definition["steps"]
        .as_array_mut()
        .expect("steps")
        .push(json!({
            "id":"b","action":code_action(json!({"x":"steps.a.output"}))
        }));
    let waiting = verifier(definition);
    assert!(matches!(
        run(&engine, &waiting, inputs.clone()).await,
        Err(EngineError::DeadlineExceeded)
    ));
    assert_eq!(ledger.used(), 0);

    let checkpoints = Arc::new(Ledger::default());
    let checkpointed = engine.with_checkpoints(
        Arc::clone(&checkpoints) as Arc<dyn Checkpoints>,
        &ExecutionState::default(),
    );
    assert!(matches!(
        run(&checkpointed, &spec, inputs).await,
        Err(EngineError::Busy(_))
    ));
    assert_eq!(ledger.used(), 0);
    assert!(
        checkpoints.attempts().is_empty(),
        "busy leaves the attempt available"
    );
}

/// The fanout array takes over both members' buffers. At peak, each
/// individual root and its destination slot must fit at the same time.
///
/// # Panics
/// Panics if the aggregate overcommits, duplicates, or loses the charges.
#[tokio::test]
async fn fanout_transfers_member_charges_and_admits_array_slots() {
    let spec = verifier(json!({
        "inputs":{"answer":{"type":"json"}},
        "steps":[{"id":"a", "foreach":{"items":"inputs.answer", "max_items":2},
            "action":code_action(json!({"x":"item"}))}],
        "requirements":[{"id":"ok","statement":"Present","check":{"kind":"assert","path":"steps.a.output","operator":"is_not_null"}}]
    }));
    let slot = size_of::<Value>() as u64;
    let ledger = wyrd_runtime::resources::ByteLedger::new(256 + 3 * slot);
    let script = Arc::new(Script {
        actions: HashMap::from([("a", Behavior::Charged(ledger.clone()))]),
        ..Script::default()
    });
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let inputs = json!({"answer":[1,2]});
    let pressure = ledger.try_charge(1).expect("pressure");
    assert!(matches!(
        run(&engine, &spec, inputs.clone()).await,
        Err(EngineError::Busy(_))
    ));
    assert_eq!(ledger.used(), 1);
    drop(pressure);
    let report = run(&engine, &spec, inputs).await.expect("the peak fits");
    assert_eq!(
        step(&report, "a").output,
        Some(json!(["x".repeat(128), "x".repeat(128)]))
    );
    assert_eq!(ledger.used(), 256 + slot);
    drop(report);
    assert_eq!(ledger.used(), 0);
}
