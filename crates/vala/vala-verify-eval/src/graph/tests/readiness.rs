//! Release order, skip causes and the values bindings resolve to.

use super::*;

/// Independent actions overlap: two steps meet at a barrier only when they
/// run together, so the bound of one concurrent block makes them miss the
/// deadline instead.
///
/// # Panics
/// Panics when the steps do not overlap under the wider bound, or overlap
/// under the bound of one.
#[tokio::test(start_paused = true)]
async fn independent_actions_overlap_within_the_concurrency_bound() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "a", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "b", "action": code_action(json!({"x": "inputs.answer"}))}
        ],
        "requirements": [{"id": "both", "statement": "Both ran", "check": {"kind": "assert", "path": "steps.b.output.ok", "operator": "equals", "expected": true}}]
    }));
    let script = || {
        let barrier = Arc::new(Barrier::new(2));
        Arc::new(Script {
            actions: HashMap::from([
                (
                    "a",
                    Behavior::Together(Arc::clone(&barrier), json!({"ok": true})),
                ),
                ("b", Behavior::Together(barrier, json!({"ok": true}))),
            ]),
            ..Script::default()
        })
    };
    let outcome = run(
        &engine(&script(), InMemoryTraceSource::new(), 2),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("overlapping steps finish");
    assert_eq!(outcome.verdict, VerificationVerdict::Passed);
    let serial = run(
        &engine(&script(), InMemoryTraceSource::new(), 1),
        &spec,
        json!({"answer": 1}),
    )
    .await;
    assert!(
        matches!(serial, Err(EngineError::DeadlineExceeded)),
        "{serial:?}"
    );
}

/// A panicking block fails the run with [`EngineError::Join`] carrying its
/// message, and the rest of its stage is dropped rather than left running.
///
/// # Panics
/// Panics when the run does not fail with the block's message or the
/// sibling block is not dropped.
#[tokio::test(start_paused = true)]
async fn a_panicking_block_fails_the_run_and_drops_its_stage() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "a", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "b", "action": code_action(json!({"x": "inputs.answer"}))}
        ],
        "requirements": [{"id": "ran", "statement": "Ran", "check": {"kind": "assert", "path": "steps.a.output.ok", "operator": "equals", "expected": true}}]
    }));
    let dropped = Arc::new(Notify::new());
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("a", Behavior::Hang(Arc::clone(&dropped))),
            ("b", Behavior::Panic("block exploded")),
        ]),
        ..Script::default()
    });
    let ran = run(
        &engine(&script, InMemoryTraceSource::new(), 2),
        &spec,
        json!({"answer": 1}),
    )
    .await;
    assert!(
        matches!(&ran, Err(EngineError::Join(message)) if message == "block exploded"),
        "{ran:?}"
    );
    tokio::time::timeout(Duration::from_secs(1), dropped.notified())
        .await
        .expect("the hanging sibling is dropped");
}

/// A dependent waits for its upstream action and that step's requirements;
/// whole-Verifier requirements run once after every stage and every
/// verdict reaches the result exactly once, in plan order.
///
/// # Panics
/// Panics when calls run out of order or a verdict is missing or repeated.
#[tokio::test(start_paused = true)]
async fn dependents_wait_for_upstream_step_requirements() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "draft", "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [{"id": "draft-ok", "statement": "Draft ok", "check": code_check(json!({"draft": "steps.draft.output"}))}]},
            {"id": "review", "action": code_action(json!({"draft": "steps.draft.output", "gate": "steps.draft.requirements.draft-ok.outcome"})),
             "requirements": [{"id": "review-ok", "statement": "Review ok", "check": code_check(json!({"review": "steps.review.output"}))}]}
        ],
        "requirements": [{"id": "final", "statement": "Final", "check": code_check(json!({"review": "steps.review.output", "answer": "inputs.answer"}))}]
    }));
    let cited = json!([{"slot": "answer", "locator": {"json_pointer": "/text"}}]);
    let script = Arc::new(Script {
        actions: HashMap::from([
            (
                "draft",
                Behavior::Attempts(Vec::new(), json!({"text": "draft"})),
            ),
            (
                "review",
                Behavior::Attempts(Vec::new(), json!({"score": 5})),
            ),
        ]),
        checks: HashMap::from([
            (
                "draft-ok",
                Ok(verdict(VerificationVerdict::Passed, cited.clone())),
            ),
            (
                "review-ok",
                Ok(verdict(VerificationVerdict::Passed, cited.clone())),
            ),
            ("final", Ok(verdict(VerificationVerdict::Passed, cited))),
        ]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"text": "hi"}}),
    )
    .await
    .expect("outcome");
    assert_eq!(
        script.calls(),
        [
            "action:draft",
            "check:draft-ok",
            "action:review",
            "check:review-ok",
            "check:final"
        ]
    );
    let ids: Vec<_> = outcome
        .requirements
        .iter()
        .map(|r| {
            (
                r.result.id.as_str(),
                r.result.step.as_ref().map(TaskId::as_str),
            )
        })
        .collect();
    assert_eq!(
        ids,
        [
            ("draft-ok", Some("draft")),
            ("review-ok", Some("review")),
            ("final", None)
        ]
    );
    let steps: Vec<_> = outcome
        .steps
        .iter()
        .map(|s| (s.id.as_str(), s.status, s.attempts))
        .collect();
    assert_eq!(
        steps,
        [
            ("draft", StepStatus::Succeeded, 1),
            ("review", StepStatus::Succeeded, 1)
        ]
    );
    assert_eq!(step(&outcome, "review").output, Some(json!({"score": 5})));
    assert_eq!(outcome.verdict, VerificationVerdict::Passed);
}

/// Intentional skips are not applicable through dependent steps, failures
/// and their blocked descendants are inconclusive, failure wins when both
/// causes reach one check, missing values never call a check, and a
/// status-only read is still judged.
///
/// # Panics
/// Panics when an outcome, step status, or call differs.
#[tokio::test(start_paused = true)]
async fn skip_causes_propagate_and_failure_wins() {
    let assert_present = |id: &str, path: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": "is_not_null"}});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "gated", "when": {"path": "inputs.answer.draft", "operator": "equals", "expected": true},
             "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [assert_present("gated-ok", "steps.gated.output")]},
            {"id": "after-gated", "action": code_action(json!({"x": "steps.gated.output"})),
             "requirements": [assert_present("after-gated-ok", "inputs.answer")]},
            {"id": "broken", "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [assert_present("broken-ok", "inputs.answer")]},
            {"id": "after-broken", "action": code_action(json!({"x": "steps.broken.output"}))},
            {"id": "transitive", "action": code_action(json!({"x": "steps.after-broken.output"})),
             "requirements": [assert_present("transitive-ok", "inputs.answer")]}
        ],
        "requirements": [
            assert_present("needs-gated", "steps.after-gated.output"),
            {"id": "mixed", "statement": "mixed", "check": code_check(json!({"a": "steps.after-gated.output", "b": "steps.transitive.output"}))},
            {"id": "status-read", "statement": "status", "check": {"kind": "assert", "path": "steps.broken.status", "operator": "equals", "expected": "failed"}},
            {"id": "skipped-status", "statement": "status", "check": {"kind": "assert", "path": "steps.after-broken.status", "operator": "equals", "expected": "skipped"}}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([(
            "broken",
            Behavior::Attempts(
                vec![BlockError::Terminal {
                    reason: "provider rejected".to_owned(),
                }],
                json!({}),
            ),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"draft": false}}),
    )
    .await
    .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("gated-ok", RequirementOutcome::NotApplicable),
            ("after-gated-ok", RequirementOutcome::NotApplicable),
            ("broken-ok", RequirementOutcome::Inconclusive),
            ("transitive-ok", RequirementOutcome::Inconclusive),
            ("needs-gated", RequirementOutcome::NotApplicable),
            ("mixed", RequirementOutcome::Inconclusive),
            ("status-read", RequirementOutcome::Passed),
            ("skipped-status", RequirementOutcome::Passed),
        ])
    );
    let statuses: BTreeMap<_, _> = outcome
        .steps
        .iter()
        .map(|s| (s.id.as_str(), s.status))
        .collect();
    assert_eq!(
        statuses,
        BTreeMap::from([
            ("gated", StepStatus::Skipped),
            ("after-gated", StepStatus::Skipped),
            ("broken", StepStatus::Failed),
            ("after-broken", StepStatus::Skipped),
            ("transitive", StepStatus::Skipped),
        ])
    );
    assert_eq!(
        step(&outcome, "broken").reason.as_deref(),
        Some("provider rejected")
    );
    assert!(
        requirement(&outcome, "transitive-ok")
            .reason
            .contains("provider rejected")
    );
    assert!(
        !script.calls().iter().any(|call| call.starts_with("check:")),
        "no check runs on missing evidence: {:?}",
        script.calls()
    );
    assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
}

/// A requirement on an intentionally skipped step still sees its explicit
/// evidence gaps: reading a failed ancestor's output or an omitted required
/// slot is inconclusive with the failure's reason, never a quiet
/// not-applicable that lets `all` pass, while a requirement with no other
/// gap keeps the owner's skip. No check runs on missing evidence.
///
/// # Panics
/// Panics when an outcome, reason, verdict, or check call differs.
#[tokio::test(start_paused = true)]
async fn skipped_owner_keeps_failed_check_evidence() {
    let assert_present = |id: &str, path: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": "is_not_null"}});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "note": {"type": "json"}},
        "steps": [
            {"id": "broken", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "gated", "depends_on": ["broken"],
             "when": {"path": "inputs.answer.draft", "operator": "equals", "expected": true},
             "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [
                 {"id": "reads-broken", "statement": "reads-broken", "check": code_check(json!({"x": "steps.broken.output"}))},
                 assert_present("reads-missing", "inputs.note"),
                 assert_present("pure-skip", "inputs.answer")
             ]}
        ],
        "requirements": [assert_present("independent", "inputs.answer")]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([(
            "broken",
            Behavior::Attempts(
                vec![BlockError::Terminal {
                    reason: "provider rejected".to_owned(),
                }],
                json!({}),
            ),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"draft": false}}),
    )
    .await
    .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("reads-broken", RequirementOutcome::Inconclusive),
            ("reads-missing", RequirementOutcome::Inconclusive),
            ("pure-skip", RequirementOutcome::NotApplicable),
            ("independent", RequirementOutcome::Passed),
        ])
    );
    assert!(
        requirement(&outcome, "reads-broken")
            .reason
            .contains("provider rejected")
    );
    assert!(
        requirement(&outcome, "reads-missing")
            .reason
            .contains("`note` was not supplied")
    );
    assert!(
        !script.calls().iter().any(|call| call.starts_with("check:")),
        "no check runs on missing evidence: {:?}",
        script.calls()
    );
    assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
}

/// One Artifact holding `docs/a.txt`, `docs/b.txt`, and `docsx/c.txt`,
/// selected by exact file, `/`-bounded directory, or whole collection.
struct Kit;

#[async_trait]
impl EvidenceReader for Kit {
    /// Accept every citation.
    ///
    /// # Errors
    /// Never fails.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError> {
        Ok(vec![None; citations.len()])
    }

    /// Select the kit's files.
    ///
    /// # Errors
    /// Returns [`BlockError::Terminal`] for a selection matching nothing.
    async fn select(
        &self,
        _card: &wyrd_spec::reference::CardRef,
        path: Option<&str>,
    ) -> Result<Vec<String>, BlockError> {
        let files = ["docs/a.txt", "docs/b.txt", "docsx/c.txt"];
        let selected: Vec<String> = files
            .iter()
            .filter(|file| {
                path.is_none_or(|path| {
                    **file == path
                        || file
                            .strip_prefix(path)
                            .is_some_and(|rest| rest.starts_with('/'))
                })
            })
            .map(|file| (*file).to_owned())
            .collect();
        if selected.is_empty() {
            return Err(BlockError::Terminal {
                reason: "no such file".to_owned(),
            });
        }
        Ok(selected)
    }
}

/// Fixed Artifact selections mount exactly their files at selected-relative
/// paths for steps and checks alike; each file is one pinned evidence slot
/// shared by every selection reaching it, and a citation into it survives.
/// Without a reader, or for a selection matching nothing, the run is refused.
///
/// # Panics
/// Panics when a mount, slot, or refusal differs.
#[tokio::test(start_paused = true)]
async fn fixed_attachments_mount_selected_files_as_pinned_slots() {
    let kit = |path: Option<&str>| {
        let mut artifact = json!({"card": {"kind": "Artifact", "name": "kit", "version": "1.0.0"}});
        if let Some(path) = path {
            artifact["path"] = json!(path);
        }
        json!({"artifact": artifact})
    };
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "read", "action": reader_agent(json!({
            "/inputs/kit": kit(Some("docs")),
            "/inputs/one.txt": kit(Some("docs/a.txt")),
            "/inputs/answer.json": "inputs.answer",
        }))}],
        "requirements": [{"id": "judged", "statement": "s", "check": reader_agent(json!({"/inputs/all": kit(None)}))}],
    }));
    let cited = json!([{"slot": "attachment_2", "locator": {"lines": {"start": 1, "end": 1}}}]);
    let script = Arc::new(Script {
        checks: HashMap::from([("judged", Ok(verdict(VerificationVerdict::Passed, cited)))]),
        ..Script::default()
    });
    let hosted = engine(&script, InMemoryTraceSource::new(), 2).with_evidence(Arc::new(Kit));
    let outcome = run(&hosted, &spec, json!({"answer": {}}))
        .await
        .expect("outcome");
    let slot = |name: &str| BTreeSet::from([SlotName::new(name).expect("slot")]);
    let mounts: HashMap<String, BTreeMap<String, BTreeSet<SlotName>>> = script
        .mounts
        .lock()
        .expect("mounts")
        .iter()
        .map(|(id, workspace)| {
            let sources = workspace
                .iter()
                .map(|(path, input)| (path.clone(), input.sources.clone()))
                .collect();
            (id.clone(), sources)
        })
        .collect();
    assert_eq!(
        mounts["read"],
        BTreeMap::from([
            ("/inputs/answer.json".to_owned(), slot("answer")),
            ("/inputs/kit/a.txt".to_owned(), slot("attachment_0")),
            ("/inputs/kit/b.txt".to_owned(), slot("attachment_1")),
            ("/inputs/one.txt".to_owned(), slot("attachment_0")),
        ])
    );
    assert_eq!(
        mounts["judged"],
        BTreeMap::from([
            ("/inputs/all/docs/a.txt".to_owned(), slot("attachment_0")),
            ("/inputs/all/docs/b.txt".to_owned(), slot("attachment_1")),
            ("/inputs/all/docsx/c.txt".to_owned(), slot("attachment_2")),
        ])
    );
    assert_eq!(
        outcome.evidence[&SlotName::new("attachment_2").expect("slot")],
        InputDeclaration::Artifact {
            artifact: serde_json::from_value(
                json!({"kind": "Artifact", "name": "kit", "version": "1.0.0"})
            )
            .expect("card"),
            path: Some("docsx/c.txt".to_owned()),
        }
    );
    assert_eq!(
        requirement(&outcome, "judged").outcome,
        RequirementOutcome::Passed
    );

    let readerless = engine(&script, InMemoryTraceSource::new(), 2);
    assert!(matches!(
        run(&readerless, &spec, json!({"answer": {}})).await,
        Err(EngineError::InputInvalid(_))
    ));
    let missing = verifier(json!({
        "requirements": [{"id": "judged", "statement": "s", "check": reader_agent(json!({"/inputs/x": kit(Some("doc"))}))}],
    }));
    assert!(matches!(
        run(&hosted, &missing, json!({})).await,
        Err(EngineError::InputInvalid(_))
    ));
}

/// Publication references resolve to typed host mounts: a named member to
/// the successful attempt and its sources, a collection to every settled
/// producer's honest status and attempts once its requirements are judged, and a named member of a step with
/// no successful attempt to a gap that skips its consumer before it runs.
///
/// # Panics
/// Panics when a resolved mount, attempt record, or gap differs.
#[tokio::test(start_paused = true)]
async fn publication_references_resolve_to_attempts_and_statuses() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "review", "retries": 1, "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"})),
             "requirements": [{"id": "review-ok", "statement": "s", "check": code_check(json!({"r": "steps.review.output"}))}]},
            {"id": "broken", "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"}))},
            {"id": "gated", "when": {"path": "inputs.answer.go", "operator": "equals", "expected": true},
             "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"}))},
            {"id": "consume", "action": reader_agent(json!({
                "/inputs/report": "steps.review.publications.report",
                "/inputs/reviews": "steps.review.publications",
                "/inputs/broken": "steps.broken.publications",
                "/inputs/gated": "steps.gated.publications",
            }))},
            {"id": "blocked", "action": reader_agent(json!({"/inputs/report": "steps.broken.publications.report"}))},
            {"id": "none", "foreach": {"items": "inputs.answer.none", "max_items": 3},
             "action": reader_agent(json!({"/inputs/a.json": "inputs.answer"}))},
            {"id": "after-none", "action": reader_agent(json!({"/inputs/none": "steps.none.publications"}))},
        ],
        "requirements": [{"id": "ran", "statement": "s", "check": {"kind": "assert", "path": "inputs.answer", "operator": "is_not_null"}}],
    }));
    let flaky = BlockError::Retryable {
        reason: "flaky".to_owned(),
    };
    let broken = BlockError::Terminal {
        reason: "broken".to_owned(),
    };
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("review", Behavior::Attempts(vec![flaky], json!({}))),
            ("broken", Behavior::Attempts(vec![broken], json!({}))),
        ]),
        checks: HashMap::from([(
            "review-ok",
            Ok(verdict(
                VerificationVerdict::Passed,
                json!([{"slot": "answer", "locator": {"json_pointer": "/go"}}]),
            )),
        )]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"go": false, "none": []}}),
    )
    .await
    .expect("outcome");
    let consumed = script.mounts.lock().expect("mounts")["consume"].clone();
    let after_none = script.mounts.lock().expect("mounts")["after-none"].clone();
    let calls = script.calls();
    assert!(
        at(&calls, "check:review-ok") < at(&calls, "action:consume"),
        "a collection consumer waits for its producer's requirements: {calls:?}"
    );
    assert!(
        matches!(
            &after_none["/inputs/none"].value,
            CallValue::Publications { collection, .. }
                if collection.status == StepStatus::Succeeded
                    && collection.invocations.is_empty()
                    && collection.entries.is_empty()
        ),
        "an empty fanout mounts an empty successful collection: {after_none:?}"
    );
    let collection = |status, reason: Option<&str>, invocations: Vec<ProducerInvocation>| {
        CallValue::Publications {
            step: TaskId::new("x").expect("task"),
            collection: PublicationCollection {
                status,
                reason: reason.map(str::to_owned),
                speculation: Speculation::None,
                invocations,
                entries: Vec::new(),
            },
        }
    };
    let invocation = |attempt, status, reason: Option<&str>| ProducerInvocation {
        item_index: None,
        iteration_index: None,
        attempt,
        status,
        reason: reason.map(str::to_owned),
    };
    let answer = BTreeSet::from([SlotName::new("answer").expect("slot")]);
    let observed: BTreeMap<&str, (CallValue, BTreeSet<SlotName>)> = consumed
        .iter()
        .map(|(path, input)| {
            let value = match &input.value {
                CallValue::Publications { collection, .. } => CallValue::Publications {
                    step: TaskId::new("x").expect("task"),
                    collection: collection.clone(),
                },
                value => value.clone(),
            };
            (path.as_str(), (value, input.sources.clone()))
        })
        .collect();
    assert_eq!(
        observed,
        BTreeMap::from([
            (
                "/inputs/report",
                (
                    CallValue::Publication {
                        producer: Producer {
                            step_id: TaskId::new("review").expect("task"),
                            item_index: None,
                            iteration_index: None,
                            attempt: 2,
                        },
                        name: PublicationName::new("report").expect("name"),
                    },
                    answer.clone(),
                ),
            ),
            (
                "/inputs/reviews",
                (
                    collection(
                        StepStatus::Succeeded,
                        None,
                        vec![
                            invocation(1, StepStatus::Failed, Some(scope::RETRIED)),
                            invocation(2, StepStatus::Succeeded, None),
                        ],
                    ),
                    answer,
                ),
            ),
            (
                "/inputs/broken",
                (
                    collection(
                        StepStatus::Failed,
                        Some("broken"),
                        vec![invocation(1, StepStatus::Failed, Some("broken"))],
                    ),
                    BTreeSet::new(),
                ),
            ),
            (
                "/inputs/gated",
                (
                    collection(
                        StepStatus::Skipped,
                        Some("when `inputs.answer.go` was false"),
                        Vec::new(),
                    ),
                    BTreeSet::new(),
                ),
            ),
        ])
    );
    let blocked = step(&outcome, "blocked");
    assert_eq!(blocked.status, StepStatus::Skipped);
    assert!(
        blocked
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("no successful attempt to publish")),
        "{blocked:?}"
    );
    assert!(!script.calls().contains(&"action:blocked".to_owned()));
}

/// A step is released as soon as its own prerequisites complete, while an
/// unrelated step still runs. An `any_succeeded` step starts after its
/// first successful candidate; when every candidate failed or was skipped
/// it starts nothing and keeps the strongest cause; and it never waives an
/// ordinary binding.
///
/// # Panics
/// Panics when a successor waits for an unrelated step, or a step without a
/// successful candidate or with a missing binding runs.
#[tokio::test(start_paused = true)]
async fn ready_successors_do_not_wait_for_unrelated_steps() {
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "a", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "slow", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "fails", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "skipped", "when": {"path": "inputs.answer", "operator": "equals", "expected": 2},
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "after_a", "depends_on": ["a"], "action": code_action(json!({"x": "steps.a.output"}))},
            {"id": "any", "depends_on": {"any_succeeded": ["fails", "a", "slow"]},
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "none", "depends_on": {"any_succeeded": ["fails", "skipped"]},
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "strict", "depends_on": {"any_succeeded": ["a"]},
             "action": code_action(json!({"x": "steps.fails.output"}))}
        ]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("a", echo(&[1])),
            ("slow", echo(&[30])),
            (
                "fails",
                Behavior::Attempts(
                    vec![BlockError::Terminal {
                        reason: "broken".to_owned(),
                    }],
                    json!(null),
                ),
            ),
            ("after_a", echo(&[0])),
            ("any", echo(&[0])),
        ]),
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
    assert!(
        at(&calls, "action:after_a") < at(&calls, "done:slow"),
        "{calls:?}"
    );
    assert!(
        at(&calls, "action:any") < at(&calls, "done:slow"),
        "{calls:?}"
    );
    assert!(
        at(&calls, "done:a") < at(&calls, "action:any"),
        "the failed candidate does not release `any`: {calls:?}"
    );
    assert!(
        at(&calls, "done:a") < at(&calls, "action:after_a"),
        "{calls:?}"
    );
    assert_eq!(
        step(&outcome, "after_a").output,
        Some(json!({"x": {"x": 1}}))
    );
    for unrun in ["none", "strict"] {
        assert!(
            !calls.contains(&format!("action:{unrun}")),
            "{unrun}: {calls:?}"
        );
        assert_eq!(step(&outcome, unrun).status, StepStatus::Skipped, "{unrun}");
    }
    assert_eq!(step(&outcome, "none").reason.as_deref(), Some("broken"));
}

/// A step graph whose only cycle runs through a speculative guard and a
/// fanout's items is refused before any block runs, so every potential
/// edge is checked rather than only ordinary bindings.
///
/// # Panics
/// Panics when the cycle is not refused or a block runs.
#[tokio::test(start_paused = true)]
async fn invalid_step_controls_reject_before_dispatch() {
    let spec: VerifierSpec = serde_json::from_value(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "split", "foreach": {"items": "steps.merge.output", "max_items": 3},
             "action": code_action(json!({"s": "item"}))},
            {"id": "merge", "speculative": true,
             "when": {"path": "steps.split.output", "operator": "equals", "expected": []},
             "action": code_action(json!({"x": "inputs.answer"}))}
        ]
    }))
    .expect("Verifier");
    let refusal = spec.validate().expect_err("the cycle is refused");
    assert!(refusal.to_string().contains("steps"), "{refusal}");
    let script = Arc::new(Script::default());
    let refused = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &Arc::new(spec),
        json!({"answer": 1}),
    )
    .await;
    assert!(matches!(refused, Err(EngineError::Plan(_))), "{refused:?}");
    assert!(script.calls().is_empty());
}

/// A `when` that reads missing data, cannot compare, or finds a value of
/// another JSON type than it expects fails its step without a call rather
/// than skipping it as false, and a speculative
/// step whose true guard admits a failed action stays visible as failed and
/// fails, not skips, its consumer.
///
/// # Panics
/// Panics when an unevaluable condition skips or runs its step, or an
/// admitted failure is hidden.
#[tokio::test(start_paused = true)]
async fn condition_errors_and_admitted_failures_stay_failures() {
    let when = |path: &str, operator: &str, expected: Value| json!({"path": path, "operator": operator, "expected": expected});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [
            {"id": "compare", "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "missing", "when": when("steps.compare.output.absent", "equals", json!(1)),
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "mistyped", "when": when("steps.compare.output.x", "greater_than", json!("high")),
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "unlike", "when": when("steps.compare.output.x", "equals", json!(true)),
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "extra", "speculative": true, "when": when("steps.compare.output.x", "equals", json!(1)),
             "action": code_action(json!({"x": "inputs.answer"}))},
            {"id": "consumer", "action": code_action(json!({"e": "steps.extra.output"}))}
        ]
    }));
    let ledger = Arc::new(Ledger::default());
    let script = Arc::new(Script {
        actions: HashMap::from([
            ("compare", echo(&[1])),
            (
                "extra",
                Behavior::Attempts(
                    vec![BlockError::Terminal {
                        reason: "the extra review broke".to_owned(),
                    }],
                    json!(null),
                ),
            ),
        ]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 8).with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        ),
        &spec,
        json!({"answer": 1}),
    )
    .await
    .expect("outcome");
    let calls = script.calls();
    for refused in ["missing", "mistyped", "unlike"] {
        assert_eq!(
            step(&outcome, refused).status,
            StepStatus::Failed,
            "{refused}"
        );
        assert!(
            !calls.contains(&format!("action:{refused}")),
            "{refused}: {calls:?}"
        );
    }
    let extra = step(&outcome, "extra");
    assert_eq!(
        (extra.status, extra.reason.as_deref()),
        (StepStatus::Failed, Some("the extra review broke"))
    );
    assert!(
        ledger.recorded().controls.iter().any(|control| matches!(
            control,
            ControlRecord::Disposition { step, speculation: Speculation::Admitted, .. }
                if step.as_str() == "extra"
        )),
        "{:?}",
        ledger.recorded().controls
    );
    assert_ne!(step(&outcome, "consumer").status, StepStatus::Succeeded);
    assert!(!calls.contains(&"action:consumer".to_owned()), "{calls:?}");
}
