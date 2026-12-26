//! Speculative dispositions and withheld content.

use super::*;

/// A speculative step runs while its guard is pending; its consumers wait
/// for the disposition. A true guard admits its output whether the action
/// finishes before or after the guard, a known-false guard
/// makes no call, a guard that turns false cancels running work and
/// withholds it, and an unevaluable guard blocks it as a failure; ordinary
/// consumers of discarded or blocked output or named publications are never
/// called. Every
/// disposition decided after the step started is recorded, and a recorded
/// disposition wins over a re-evaluated guard; a crash before a decision
/// commits reruns nothing and decides it again the same way.
///
/// # Panics
/// Panics when a call, order, admission, or record differs.
#[tokio::test(start_paused = true)]
async fn speculative_steps_withhold_content_until_admitted() {
    let guard = |path: &str, expected: Value| json!({"path": path, "operator": "equals", "expected": expected});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "compare", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "extra", "speculative": true, "when": guard("steps.compare.output.x", json!(1)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "consumer", "action": code_action(json!({"e": "steps.extra.output"}))},
            {"id": "early", "speculative": true, "when": guard("inputs.answer", json!(99)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "dropped", "speculative": true, "when": guard("steps.compare.output.x", json!(2)),
             "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"}))},
            {"id": "blocked", "speculative": true, "when": guard("steps.compare.output.missing", json!(1)),
             "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"}))},
            {"id": "late", "speculative": true, "when": guard("steps.compare.output.x", json!(1)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "late-consumer", "action": code_action(json!({"e": "steps.late.output"}))},
            {"id": "dropped-consumer", "action": code_action(json!({"e": "steps.dropped.output"}))},
            {"id": "blocked-consumer", "action": code_action(json!({"e": "steps.blocked.output"}))},
            {"id": "dropped-named", "action": reader_agent(json!({"/inputs/r": "steps.dropped.publications.report"}))},
            {"id": "blocked-named", "action": reader_agent(json!({"/inputs/r": "steps.blocked.publications.report"}))}
        ]
    }));
    let cancelled = Arc::new(Notify::new());
    let script = || {
        Arc::new(Script {
            actions: HashMap::from([
                ("compare", echo(&[5])),
                ("extra", echo(&[1])),
                ("consumer", echo(&[])),
                ("dropped", Behavior::Hang(Arc::clone(&cancelled))),
                ("blocked", echo(&[])),
                ("late", echo(&[9])),
                ("late-consumer", echo(&[])),
                ("dropped-consumer", echo(&[])),
                ("blocked-consumer", echo(&[])),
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
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = first.calls();
    assert!(
        at(&calls, "done:extra") < at(&calls, "done:compare"),
        "{calls:?}"
    );
    assert!(
        at(&calls, "done:compare") < at(&calls, "action:consumer"),
        "{calls:?}"
    );
    assert_eq!(
        step(&outcome, "consumer").output,
        Some(json!({"e": {"y": 1}}))
    );
    assert!(
        at(&calls, "done:compare") < at(&calls, "done:late")
            && at(&calls, "done:late") < at(&calls, "action:late-consumer"),
        "an action finishing after its true guard is admitted on completion: {calls:?}"
    );
    assert_eq!(
        step(&outcome, "late-consumer").output,
        Some(json!({"e": {"y": 1}}))
    );
    for excluded in [
        "dropped-consumer",
        "blocked-consumer",
        "dropped-named",
        "blocked-named",
    ] {
        let consumer = step(&outcome, excluded);
        assert!(
            consumer.status != StepStatus::Succeeded && consumer.output.is_none(),
            "{consumer:?}"
        );
        assert!(
            !calls.contains(&format!("action:{excluded}")),
            "an ordinary consumer never receives excluded output: {calls:?}"
        );
    }
    assert!(!calls.contains(&"action:early".to_owned()), "{calls:?}");
    assert!(calls.contains(&"action:dropped".to_owned()), "{calls:?}");
    tokio::time::timeout(Duration::from_secs(1), cancelled.notified())
        .await
        .expect("the discarded work is cancelled");
    for (id, status, attempts) in [
        ("early", StepStatus::Skipped, 0),
        ("dropped", StepStatus::Skipped, 1),
        ("blocked", StepStatus::Failed, 1),
    ] {
        let withheld = step(&outcome, id);
        assert_eq!(
            (withheld.status, withheld.output.clone(), withheld.attempts),
            (status, None, attempts),
            "{id}"
        );
    }
    let disposition = |id: &str| {
        ledger
            .recorded()
            .controls
            .iter()
            .find_map(|control| match control {
                ControlRecord::Disposition {
                    step, speculation, ..
                } if step.as_str() == id => Some(*speculation),
                _ => None,
            })
    };
    assert_eq!(disposition("extra"), Some(Speculation::Admitted));
    assert_eq!(disposition("late"), Some(Speculation::Admitted));
    assert_eq!(disposition("dropped"), Some(Speculation::Discarded));
    assert_eq!(disposition("blocked"), Some(Speculation::Blocked));
    assert_eq!(
        disposition("early"),
        Some(Speculation::Discarded),
        "a guard known at dispatch is recorded too"
    );

    let recovered = script();
    let controls_only = ExecutionState {
        controls: ledger.recorded().controls,
        ..ExecutionState::default()
    };
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &controls_only,
        ),
        &spec,
        json!({"answer": 2}),
    )
    .await
    .expect("recovered outcome");
    assert_eq!(step(&outcome, "extra").output, Some(json!({"y": 2})));
    assert_eq!(step(&outcome, "dropped").status, StepStatus::Skipped);
    assert!(!recovered.calls().contains(&"action:dropped".to_owned()));

    let resumed = script();
    let outcome = run(
        &engine(&resumed, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("resumed outcome");
    for (id, status) in [
        ("dropped", StepStatus::Skipped),
        ("blocked", StepStatus::Failed),
    ] {
        let withheld = step(&outcome, id);
        assert_eq!(
            (withheld.status, withheld.attempts),
            (status, 1),
            "{id}: a recorded disposition keeps the attempt that ran"
        );
        assert!(!resumed.calls().contains(&format!("action:{id}")), "{id}");
    }

    let undecided = script();
    let recorded = ledger.recorded();
    let before_decisions = ExecutionState {
        controls: recorded
            .controls
            .iter()
            .filter(|control| !matches!(control, ControlRecord::Disposition { .. }))
            .cloned()
            .collect(),
        ..recorded
    };
    let outcome = run(
        &engine(&undecided, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::new(Ledger::default()) as Arc<dyn Checkpoints>,
            &before_decisions,
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome recovered before its decisions");
    assert_eq!(step(&outcome, "extra").output, Some(json!({"y": 1})));
    for (id, status) in [
        ("dropped", StepStatus::Skipped),
        ("blocked", StepStatus::Failed),
    ] {
        let withheld = step(&outcome, id);
        assert_eq!(
            (withheld.status, withheld.output.clone()),
            (status, None),
            "{id}: a crash before the decision commits decides it again the same way"
        );
    }
    for id in ["compare", "extra", "dropped", "blocked"] {
        assert!(
            !undecided.calls().contains(&format!("action:{id}")),
            "{id} reran: {:?}",
            undecided.calls()
        );
    }
}

/// A speculative step whose guard is already decided when it is dispatched
/// records that decision before its contribution is visible: admitted,
/// discarded, and blocked alike, including one withheld without a call. A
/// rerun from the recorded decisions reproduces each without recording it
/// again or calling a withheld action.
///
/// # Panics
/// Panics when a known decision is not recorded, is recorded again on
/// recovery, or recovery changes an admission.
#[tokio::test(start_paused = true)]
async fn speculative_guards_known_at_dispatch_are_recorded() {
    let guard = |path: &str, expected: Value| json!({"path": path, "operator": "equals", "expected": expected});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "compare", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "admitted", "speculative": true, "depends_on": ["compare"],
             "when": guard("steps.compare.output.x", json!(1)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "discarded", "speculative": true, "depends_on": ["compare"],
             "when": guard("steps.compare.output.x", json!(2)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "blocked", "speculative": true, "depends_on": ["compare"],
             "when": guard("steps.compare.output.missing", json!(1)),
             "action": code_action(json!({"y": "inputs.answer"}))},
            {"id": "consumer", "action": code_action(json!({"e": "steps.admitted.output"}))}
        ]
    }));
    let script = || {
        Arc::new(Script {
            actions: HashMap::from([
                ("compare", echo(&[1])),
                ("admitted", echo(&[1])),
                ("consumer", echo(&[])),
            ]),
            ..Script::default()
        })
    };
    let dispositions = |ledger: &Ledger| -> Vec<(String, Speculation)> {
        ledger
            .recorded()
            .controls
            .iter()
            .filter_map(|control| match control {
                ControlRecord::Disposition {
                    step, speculation, ..
                } => Some((step.as_str().to_owned(), *speculation)),
                ControlRecord::Items { .. } => None,
            })
            .collect()
    };
    let first = script();
    let ledger = Arc::new(Ledger::default());
    let outcome = run(
        &engine(&first, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let mut recorded = dispositions(&ledger);
    recorded.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        recorded,
        vec![
            ("admitted".to_owned(), Speculation::Admitted),
            ("blocked".to_owned(), Speculation::Blocked),
            ("discarded".to_owned(), Speculation::Discarded),
        ]
    );
    assert_eq!(
        step(&outcome, "consumer").output,
        Some(json!({"e": {"y": 1}}))
    );
    for (id, status) in [
        ("discarded", StepStatus::Skipped),
        ("blocked", StepStatus::Failed),
    ] {
        let withheld = step(&outcome, id);
        assert_eq!((withheld.status, withheld.attempts), (status, 0), "{id}");
        assert!(!first.calls().contains(&format!("action:{id}")), "{id}");
    }

    let recovered = script();
    let rerun = Arc::new(Ledger::default());
    let outcome = run(
        &engine(&recovered, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&rerun) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("recovered outcome");
    assert_eq!(step(&outcome, "admitted").status, StepStatus::Succeeded);
    assert!(
        dispositions(&rerun).is_empty(),
        "a restored decision is not recorded again: {:?}",
        dispositions(&rerun)
    );
}
