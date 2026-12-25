//! Verdicts, citation classification and recovered claims.

use super::*;

/// Agent and code verdicts keep their authored outcome, a pass with no
/// citation included, and `decide` aggregates them unchanged; a citation of a
/// source the check cannot reach is rejected with its reason, never dropped
/// or accepted, and a check error stays inconclusive with its reason.
///
/// # Panics
/// Panics when an outcome, citation, or reason differs.
#[tokio::test(start_paused = true)]
async fn hosted_check_verdicts_are_kept_as_authored() {
    let check = |id: &str| json!({"id": id, "statement": id, "check": code_check(json!({"answer": "inputs.answer", "claim": "requirement.statement"}))});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "policy": {"type": "json"}},
        "requirements": [check("cited"), check("uncited"), check("unsure"), check("elsewhere"), check("errored"), check("rejected")]
    }));
    let answer = json!([{"slot": "answer", "locator": {"json_pointer": "/text"}}]);
    let policy = json!([{"slot": "policy", "locator": {"page": 1}}]);
    let script = Arc::new(Script {
        checks: HashMap::from([
            (
                "cited",
                Ok(verdict(VerificationVerdict::Passed, answer.clone())),
            ),
            (
                "uncited",
                Ok(verdict(VerificationVerdict::Passed, json!([]))),
            ),
            (
                "unsure",
                Ok(verdict(VerificationVerdict::Inconclusive, json!([]))),
            ),
            (
                "elsewhere",
                Ok(verdict(VerificationVerdict::Passed, policy)),
            ),
            (
                "errored",
                Err(BlockError::Terminal {
                    reason: "invalid verdict".to_owned(),
                }),
            ),
            (
                "rejected",
                Ok(verdict(VerificationVerdict::Failed, json!([]))),
            ),
        ]),
        ..Script::default()
    });
    let hosted = engine(&script, InMemoryTraceSource::new(), 4);
    let outcome = run(
        &hosted,
        &spec,
        json!({"answer": {"text": "hi"}, "policy": {}}),
    )
    .await
    .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("cited", RequirementOutcome::Passed),
            ("uncited", RequirementOutcome::Passed),
            ("unsure", RequirementOutcome::Inconclusive),
            ("elsewhere", RequirementOutcome::Passed),
            ("errored", RequirementOutcome::Inconclusive),
            ("rejected", RequirementOutcome::Failed),
        ])
    );
    assert_eq!(requirement(&outcome, "cited").citations.len(), 1);
    assert_eq!(requirement(&outcome, "uncited").reason, "scripted");
    assert_eq!(requirement(&outcome, "unsure").reason, "scripted");
    let elsewhere = requirement(&outcome, "elsewhere");
    assert!(elsewhere.citations.is_empty());
    assert_eq!(
        elsewhere.rejected_citations[0].reason,
        "slot policy is not evidence this check reaches"
    );
    assert_eq!(requirement(&outcome, "errored").reason, "invalid verdict");
    assert_eq!(outcome.verdict, VerificationVerdict::Failed);

    let passes = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [check("cited"), check("uncited")]
    }));
    let outcome = run(&hosted, &passes, json!({"answer": {"text": "hi"}}))
        .await
        .expect("outcome");
    assert_eq!(outcome.verdict, VerificationVerdict::Passed);
}

/// Locates a citation's JSON pointer in pinned JSON evidence, and cannot
/// read the `flaky` slot now: [`BlockError::Retryable`], or
/// [`BlockError::Busy`] once `busy` is set.
#[derive(Default)]
struct Pointers {
    /// The run's pinned evidence, as admitted.
    pinned: Mutex<Arc<BTreeMap<SlotName, InputDeclaration>>>,
    /// Whether the `flaky` slot is busy rather than retryable.
    busy: bool,
    /// Every precise citation the reader was asked to locate.
    located: Mutex<Vec<Citation>>,
}

#[async_trait]
impl EvidenceReader for Pointers {
    /// Reject a citation of an unpinned slot or an absent pointer.
    ///
    /// # Errors
    /// Returns the transient failure of a `flaky` citation.
    ///
    /// # Panics
    /// Panics when a lock is poisoned.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError> {
        let pinned = Arc::clone(&self.pinned.lock().expect("pinned"));
        citations
            .iter()
            .map(|citation| {
                if citation.slot.as_str() == "flaky" {
                    let reason = "storage unavailable".to_owned();
                    return Err(if self.busy {
                        BlockError::Busy { reason }
                    } else {
                        BlockError::Retryable { reason }
                    });
                }
                let Some(InputDeclaration::Json { value }) = pinned.get(&citation.slot) else {
                    return Ok(Some(format!("slot {} is not pinned", citation.slot)));
                };
                let Some(locator) = &citation.locator else {
                    return Ok(None);
                };
                self.located
                    .lock()
                    .expect("located")
                    .push((*citation).clone());
                Ok(match locator {
                    Locator::JsonPointer(pointer) if value.pointer(pointer).is_some() => None,
                    _ => Some(format!("slot {} has no such location", citation.slot)),
                })
            })
            .collect()
    }

    /// Keep the admitted evidence.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the lock is poisoned.
    async fn admit(
        &self,
        _slots: &BTreeMap<SlotName, InputSlot>,
        evidence: &Arc<BTreeMap<SlotName, InputDeclaration>>,
    ) -> Result<(), EngineError> {
        *self.pinned.lock().expect("pinned") = Arc::clone(evidence);
        Ok(())
    }
}

/// An inline direct-Verdict Agent check over `answer`, needing an accepted
/// citation when `required`.
///
/// # Panics
/// Panics when the shared Agent check is not a JSON object.
fn citing_agent(required: bool) -> Value {
    let mut check = answer_agent();
    check["inputs"] = json!({"answer": "inputs.answer"});
    check.as_object_mut().expect("check").remove("workspace");
    check["agent"]["tool_names"] = json!([]);
    check["agent"]["prompt"]["messages"] = json!([{"role": "user", "content": "Judge ${answer}"}]);
    if required {
        check["citations_required"] = json!(true);
    }
    check
}

/// Settle claims, then recover their saved result with no executor answers.
///
/// # Panics
/// Panics if a settled claim changes or needs another invocation on recovery.
async fn recorded_claims(
    script: &Arc<Script>,
    spec: &Arc<VerifierSpec>,
    inputs: Value,
) -> Retained<ExecutedOutcome> {
    let ledger = Arc::new(Ledger::default());
    let hosted = engine(script, InMemoryTraceSource::new(), 2)
        .with_evidence(Arc::new(Pointers::default()))
        .with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ExecutionState::default(),
        );
    let outcome = run(&hosted, spec, inputs.clone()).await.expect("claims");
    let recovered = Arc::new(Script::default());
    let resumed = engine(&recovered, InMemoryTraceSource::new(), 2)
        .with_evidence(Arc::new(Pointers::default()))
        .with_checkpoints(
            Arc::clone(&ledger) as Arc<dyn Checkpoints>,
            &ledger.recorded(),
        );
    let saved = run(&resumed, spec, inputs).await.expect("saved claims");
    assert!(recovered.calls().is_empty());
    assert_eq!(saved.verdict, outcome.verdict);
    assert_eq!(saved.requirements, outcome.requirements);
    outcome
}

/// Only the candidate named in the original evidence earns a citation,
/// both across whole-Verifier claims and across invocations of one step.
///
/// # Panics
/// Panics if candidate binding, evidence attribution, or aggregation differs.
#[tokio::test(start_paused = true)]
async fn mandatory_claims_keep_their_own_evidence() {
    let claim = |id: &str, binding: &str| {
        let mut check = citing_agent(true);
        check["inputs"] = json!({"answer": binding, "document": "inputs.document"});
        check["agent"]["prompt"]["messages"] =
            json!([{"role":"user","content":"Judge ${answer} against ${document}"}]);
        json!({"id":id, "statement":id, "check":check})
    };
    let inputs = json!({"candidates":{"type":"json"}, "document":{"type":"json"}});
    let siblings = verifier(json!({
        "inputs":inputs,
        "requirements":[claim("first","inputs.candidates[0]"), claim("second","inputs.candidates[1]")]
    }));
    let fanout = verifier(json!({
        "inputs":inputs,
        "steps":[{"id":"review", "foreach":{"items":"inputs.candidates","max_items":2},
            "action":code_action(json!({"candidate":"item"})),
            "requirements":[claim("supported","steps.review.output.candidate")]}]
    }));
    let script = Arc::new(Script {
        actions: HashMap::from([("review", echo(&[]))]),
        judge_candidate: true,
        ..Script::default()
    });
    for (spec, step, ids, indexes) in [
        (&siblings, None, ["first", "second"], [None, None]),
        (
            &fanout,
            Some("review"),
            ["supported"; 2],
            [Some(0), Some(1)],
        ),
    ] {
        for supported in 0..2 {
            let candidates = ["alpha", "beta"];
            let outcome = recorded_claims(
                &script,
                spec,
                json!({"candidates":candidates, "document":candidates[supported]}),
            )
            .await;
            assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
            assert_eq!(outcome.requirements.len(), 2);
            for (i, id) in ids.iter().enumerate() {
                let result = outcome
                    .requirements
                    .iter()
                    .map(|r| &r.result)
                    .find(|r| r.id.as_str() == *id && r.item_index == indexes[i])
                    .expect("distinct claim identity");
                assert_eq!(result.step.as_ref().map(TaskId::as_str), step);
                assert!(result.rejected_citations.is_empty());
                assert!(result.detail.is_none());
                if i == supported {
                    assert_eq!(result.outcome, RequirementOutcome::Passed);
                    assert_eq!(json!(result.citations), json!([{"slot":"document"}]));
                } else {
                    assert_eq!(result.outcome, RequirementOutcome::Inconclusive);
                    assert!(result.reason.contains("no accepted citation"), "{result:?}");
                    assert!(result.citations.is_empty());
                }
            }
        }
    }
}

/// The check output carrying the Verdict `answer` decodes to.
///
/// # Panics
/// Panics when `answer` is not a Verdict.
fn authored_answer(answer: Value) -> CheckOutput {
    CheckOutput {
        verdict: serde_json::from_value(answer).expect("Verdict"),
        actual: None,
        detail: None,
        provenance: None,
        consumed: BTreeSet::new(),
    }
}

/// Only an accepted, opted-in inconclusive counts as an authored abstention.
/// Custom data cannot assign server detail, even when it names that detail.
///
/// # Panics
/// Panics on incorrect settlement or pass-rate accounting.
#[tokio::test(start_paused = true)]
async fn authored_abstention_is_applicable_and_server_owned() {
    let mut check = citing_agent(true);
    check["agent"]["prompt"]["response_format"] = json!({"kind":"verdict", "data":{
        "type":"object", "required":["detail"], "additionalProperties":false,
        "properties":{"detail":{"type":"string"}}
    }});
    let data = json!({"detail":"abstention"});
    let citation = json!({"slot":"answer", "locator":{"json_pointer":"/text"}, "quote":"valid"});
    let bad = json!({"slot":"answer", "locator":{"json_pointer":"/absent"}, "quote":"valid"});
    let answer = |outcome: &str, citations: Value| {
        json!({
            "outcome":outcome, "reason":"cannot establish scope","citations":citations,"data":data
        })
    };
    let empty = answer("inconclusive", json!([]));
    let inputs = json!({"answer":{"text":"valid"}});
    for enabled in [false, true] {
        if enabled {
            check["allow_uncited_inconclusive"] = json!(true);
        }
        for (response, accepted, marked) in [
            (answer("passed", json!([citation])), true, false),
            (answer("inconclusive", json!([citation])), true, enabled),
            (empty.clone(), enabled, enabled),
            (answer("passed", json!([])), false, false),
            (answer("failed", json!([])), false, false),
            (answer("inconclusive", json!([citation, bad])), false, false),
            (answer("inconclusive", json!([bad])), false, false),
        ] {
            let output = authored_answer(response.clone());
            let script = Arc::new(Script {
                checks: HashMap::from([("claim", Ok(output))]),
                ..Script::default()
            });
            for threshold in [0.5, 0.51] {
                let spec = verifier(json!({
                    "inputs":{"answer":{"type":"json"}},
                    "requirements":[
                        {"id":"present","statement":"present","check":{"kind":"assert","path":"inputs.answer","operator":"is_not_null"}},
                        {"id":"claim","statement":"claim","check":check}
                    ],
                    "decide":{"pass_rate":{"threshold":threshold}}
                }));
                let outcome = recorded_claims(&script, &spec, inputs.clone()).await;
                let result = requirement(&outcome, "claim");
                let passed = accepted && response["outcome"] == "passed";
                assert_eq!(
                    result.outcome,
                    if passed {
                        RequirementOutcome::Passed
                    } else {
                        RequirementOutcome::Inconclusive
                    }
                );
                assert_eq!(
                    outcome.verdict,
                    if passed || threshold <= 0.5 {
                        VerificationVerdict::Passed
                    } else {
                        VerificationVerdict::Inconclusive
                    }
                );
                assert_eq!(
                    json!(result.detail),
                    if marked {
                        json!("abstention")
                    } else {
                        Value::Null
                    }
                );
                if accepted {
                    assert_eq!(result.reason, response["reason"]);
                    assert_eq!(json!(result.data), data);
                    assert_eq!(json!(result.citations), response["citations"]);
                    assert!(result.rejected_citations.is_empty());
                } else {
                    assert!(result.data.is_none() && result.citations.is_empty());
                    assert_ne!(result.reason, response["reason"]);
                    if response["citations"] == json!([]) {
                        assert!(result.rejected_citations.is_empty());
                        assert!(result.reason.contains("no accepted citation"));
                    } else {
                        assert_eq!(result.rejected_citations.len(), 1);
                        assert_eq!(json!(result.rejected_citations[0].citation), bad);
                        assert!(
                            result.rejected_citations[0]
                                .reason
                                .contains("no such location")
                        );
                    }
                }
            }
        }
    }
}

/// Only settlement sees the retained pull request. Keep the cited pointer and
/// quote fixed while changing the original, then require a quote in passage mode.
///
/// # Panics
/// Panics if a mismatched or missing highlight supports a passage judgment.
#[tokio::test(start_paused = true)]
async fn pull_request_passages_are_checked_against_the_settled_extraction() {
    let mut check = citing_agent(true);
    check["inputs"] = json!({"answer":"steps.extract.output"});
    for passage in [false, true] {
        if passage {
            check["citation_precision"] = json!("passage");
        }
        let spec = verifier(json!({
            "steps":[{"id":"extract","action":{"kind":"extract","extractor":"pull_request"}}],
            "requirements":[{"id":"claim","statement":"review the change","check":check}]
        }));
        for (original, quote, accepted) in [
            ("limit 500", Some("500"), true),
            ("limit 501", Some("500"), false),
            ("limit 500", None, !passage),
        ] {
            let citation = json!({"slot":PULL_REQUEST_SOURCE,"locator":{"json_pointer":"/pr/title"},"quote":quote});
            let output = verdict(VerificationVerdict::Passed, json!([citation]));
            let canonical = output.verdict.citations[0].clone();
            let script = Arc::new(Script {
                actions: HashMap::from([(
                    "extract",
                    Behavior::Attempts(vec![], json!({"pr":{"title":original}})),
                )]),
                checks: HashMap::from([("claim", Ok(output))]),
                ..Script::default()
            });
            let outcome = run(
                &engine(&script, InMemoryTraceSource::new(), 1),
                &spec,
                json!({}),
            )
            .await
            .expect("review");
            let result = requirement(&outcome, "claim");
            if accepted {
                assert_eq!(outcome.verdict, VerificationVerdict::Passed);
                assert_eq!(result.citations, [canonical]);
                assert!(result.rejected_citations.is_empty());
            } else {
                assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
                assert!(result.citations.is_empty() && result.detail.is_none());
                assert_eq!(result.rejected_citations.len(), 1);
                assert_eq!(result.rejected_citations[0].citation, canonical);
                assert!(!result.rejected_citations[0].reason.is_empty());
            }
        }
    }
}

/// Unreadable originals, missing input and provider failures never become
/// authored abstentions, even with the waiver enabled.
///
/// # Panics
/// Panics on a lost failure classification, synthetic judgment, or spurious dispatch.
#[tokio::test(start_paused = true)]
async fn abstention_never_masks_operational_failures() {
    let mut check = citing_agent(true);
    check["inputs"] = json!({"answer":"inputs.flaky"});
    let input = json!({"flaky":{"text":"evidence"}});
    for enabled in [false, true] {
        if enabled {
            check["allow_uncited_inconclusive"] = json!(true);
            check["citation_precision"] = json!("passage");
        }
        let spec = verifier(json!({
            "inputs":{"flaky":{"type":"json"}},
            "requirements":[{"id":"claim","statement":"claim","check":check}]
        }));
        let supplied = verdict(
            VerificationVerdict::Inconclusive,
            json!([
                {"slot":"flaky","locator":{"json_pointer":"/text"},"quote":"evidence"}
            ]),
        );
        let script = Arc::new(Script {
            checks: HashMap::from([("claim", Ok(supplied))]),
            ..Script::default()
        });
        let hosted = engine(&script, InMemoryTraceSource::new(), 1)
            .with_evidence(Arc::new(Pointers::default()));
        let missing = run(&hosted, &spec, json!({})).await.expect("missing input");
        assert!(script.calls().is_empty());
        let unavailable = run(&hosted, &spec, input.clone())
            .await
            .expect("storage failure");
        let provider = Arc::new(Script {
            checks: HashMap::from([(
                "claim",
                Err(BlockError::Retryable {
                    reason: "provider unavailable".to_owned(),
                }),
            )]),
            ..Script::default()
        });
        let failed = run(
            &engine(&provider, InMemoryTraceSource::new(), 1),
            &spec,
            input.clone(),
        )
        .await
        .expect("provider failure");
        for (outcome, reason) in [
            (missing, "was not supplied"),
            (unavailable, "storage unavailable"),
            (failed, "provider unavailable"),
        ] {
            let result = requirement(&outcome, "claim");
            assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
            assert_eq!(result.outcome, RequirementOutcome::Inconclusive);
            assert!(result.reason.contains(reason), "{result:?}");
            assert!(result.detail.is_none() && result.data.is_none());
            assert!(result.citations.is_empty() && result.rejected_citations.is_empty());
        }
        let busy =
            engine(&script, InMemoryTraceSource::new(), 1).with_evidence(Arc::new(Pointers {
                busy: true,
                ..Pointers::default()
            }));
        assert!(matches!(run(&busy, &spec, input.clone()).await,
            Err(EngineError::Busy(reason)) if reason == "storage unavailable"));
    }
}

/// Each supplied citation is classified on its own: a reachable, located one
/// is accepted, and an unreachable or unlocated one is rejected with its
/// reason without changing an optional check's judgment; a whole-source
/// citation is accepted without locating anything. A check requiring
/// citations is inconclusive, any outcome, with none accepted or with one
/// rejected, which stays listed. A transient evidence failure is never a rejection,
/// even after a known-invalid citation: it stays inconclusive, or busy.
///
/// # Panics
/// Panics when an outcome, accepted or rejected citation, or reason differs.
#[tokio::test(start_paused = true)]
async fn citations_are_classified_without_losing_the_judgment() {
    let check = |id: &str, check: Value| json!({"id": id, "statement": id, "check": check});
    let code = || code_check(json!({"answer": "inputs.answer"}));
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "policy": {"type": "json"}, "flaky": {"type": "json"}},
        "requirements": [
            check("mixed", code()),
            check("whole", code()),
            check("required-none", citing_agent(true)),
            check("required-mixed", citing_agent(true)),
            check("required-empty", citing_agent(true)),
            check("optional-agent", citing_agent(false)),
            check("transient", code_check(json!({"answer": "inputs.answer", "flaky": "inputs.flaky"}))),
        ]
    }));
    let text = json!({"slot": "answer", "locator": {"json_pointer": "/text"}});
    let missing = json!({"slot": "answer", "locator": {"json_pointer": "/note"}});
    let unreachable = json!({"slot": "policy", "locator": {"json_pointer": ""}});
    let whole = json!({"slot": "answer"});
    let flaky = json!({"slot": "flaky", "locator": {"json_pointer": ""}});
    let scripted = |outcome, citations: Value| Ok(verdict(outcome, citations));
    let script = Arc::new(Script {
        checks: HashMap::from([
            (
                "mixed",
                scripted(
                    VerificationVerdict::Passed,
                    json!([text, missing, unreachable]),
                ),
            ),
            (
                "whole",
                scripted(VerificationVerdict::Failed, json!([whole])),
            ),
            (
                "required-none",
                scripted(VerificationVerdict::Passed, json!([missing])),
            ),
            (
                "required-mixed",
                scripted(VerificationVerdict::Failed, json!([missing, text])),
            ),
            (
                "required-empty",
                scripted(VerificationVerdict::Inconclusive, json!([])),
            ),
            (
                "optional-agent",
                scripted(VerificationVerdict::Passed, json!([missing])),
            ),
            (
                "transient",
                scripted(VerificationVerdict::Passed, json!([missing, flaky])),
            ),
        ]),
        ..Script::default()
    });
    let reader = Arc::new(Pointers::default());
    let hosted = engine(&script, InMemoryTraceSource::new(), 4)
        .with_evidence(Arc::clone(&reader) as Arc<dyn EvidenceReader>);
    let inputs = json!({"answer": {"text": "hi"}, "policy": {}, "flaky": {}});
    let outcome = run(&hosted, &spec, inputs.clone()).await.expect("outcome");

    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("mixed", RequirementOutcome::Passed),
            ("whole", RequirementOutcome::Failed),
            ("required-none", RequirementOutcome::Inconclusive),
            ("required-mixed", RequirementOutcome::Inconclusive),
            ("required-empty", RequirementOutcome::Inconclusive),
            ("optional-agent", RequirementOutcome::Passed),
            ("transient", RequirementOutcome::Inconclusive),
        ])
    );
    let cited =
        |id: &str| serde_json::to_value(&requirement(&outcome, id).citations).expect("json");
    let rejected = |id: &str| {
        requirement(&outcome, id)
            .rejected_citations
            .iter()
            .map(|rejected| {
                (
                    serde_json::to_value(&rejected.citation).expect("json"),
                    rejected.reason.as_str(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(cited("mixed"), json!([text]));
    assert_eq!(
        rejected("mixed"),
        [
            (missing.clone(), "slot answer has no such location"),
            (
                unreachable,
                "slot policy is not evidence this check reaches"
            ),
        ]
    );
    assert_eq!(
        requirement(&outcome, "mixed").reason,
        "scripted",
        "the judgment is kept"
    );
    assert_eq!(
        (cited("whole"), rejected("whole")),
        (json!([whole]), vec![])
    );
    assert_eq!(cited("required-none"), json!([]));
    assert_eq!(
        rejected("required-none"),
        [(missing.clone(), "slot answer has no such location")]
    );
    assert!(
        requirement(&outcome, "required-none")
            .reason
            .contains("no accepted citation"),
        "{}",
        requirement(&outcome, "required-none").reason
    );
    assert_eq!(
        rejected("required-mixed"),
        [(missing.clone(), "slot answer has no such location")]
    );
    assert!(
        requirement(&outcome, "required-mixed")
            .reason
            .contains("one it supplied was rejected"),
        "{}",
        requirement(&outcome, "required-mixed").reason
    );
    assert!(
        requirement(&outcome, "required-empty")
            .reason
            .contains("no accepted citation")
    );
    assert_eq!(cited("optional-agent"), json!([]));
    assert_eq!(rejected("optional-agent").len(), 1);
    let transient = requirement(&outcome, "transient");
    assert_eq!(
        (
            transient.reason.as_str(),
            transient.citations.len(),
            transient.rejected_citations.len()
        ),
        ("storage unavailable", 0, 0),
        "a transient failure is never a rejection"
    );
    assert!(
        !reader
            .located
            .lock()
            .expect("located")
            .iter()
            .any(|citation| citation.locator.is_none()),
        "a whole-source citation is never located"
    );

    let busy = Arc::new(Pointers {
        busy: true,
        ..Pointers::default()
    });
    let refused = engine(&script, InMemoryTraceSource::new(), 4)
        .with_evidence(busy as Arc<dyn EvidenceReader>);
    assert!(matches!(
        run(&refused, &spec, inputs).await,
        Err(EngineError::Busy(reason)) if reason == "storage unavailable"
    ));
}
