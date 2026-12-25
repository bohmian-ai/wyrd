//! Agent checks: the  format, custom data, citation slots and phases.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use skald_spec::{ProviderRequest, ProviderResponse};
use tokio::time::Instant;
use vala_verify_agent::AGENT_PHASE_DURATION_SECONDS;
use vala_verify_eval::{
    ActionExecutor, BlockCall, BlockError, CallInput, CallValue, CheckExecutor, Position,
    ToolCallsOwner,
};
use wyrd_benchmark::MetricValue;
use wyrd_spec::card::verifier::Check;
use wyrd_spec::ids::SlotName;
use wyrd_spec::verification::VerificationVerdict;
use wyrd_spec::verification::execution::{InputDeclaration, RequirementOutcome};

use crate::support::{
    FixedToolset, PinnedDeck, agent, check, executor, from_deck, input, named_judge, once,
    openai_text_response, read_call, recorded, recording, sourced, tid, verdict_prompt,
};

/// The Agent executor returns its check's Verdict as the Agent authored it,
/// citations unfiltered. Through the engine every valid verdict keeps its
/// outcome, an uncited pass included. A citation the check cannot reach is
/// already refused at the provider by its narrowed format; one with no
/// location in its pinned evidence is rejected with its reason, never dropped
/// or accepted, while the optional-citation judgment is kept. A whole-source
/// citation, `null` in the model's answer, is accepted without a locator.
///
/// # Panics
/// Panics when a verdict is rewritten, a citation dropped, or an invalid
/// citation accepted.
#[tokio::test(flavor = "multi_thread")]
async fn check_agent_verdicts_are_kept_and_citations_validated() {
    let answer = |outcome: &str, citations: &Value| {
        openai_text_response(
            &json!({"outcome": outcome, "reason": "judged", "citations": citations}).to_string(),
        )
    };
    let unreachable = json!([{"slot": "policy", "locator": {"page": 1}, "quote": null}]);
    let authored =
        executor(vec![answer("passed", &unreachable)]).with_evidence(Arc::new(PinnedDeck));
    let output = check(
        &authored,
        &once(agent(verdict_prompt(), &[])),
        from_deck(json!("x")),
    )
    .await
    .expect("the check runs");
    assert_eq!(output.verdict.outcome, VerificationVerdict::Passed);
    assert_eq!(
        serde_json::to_value(&output.verdict.citations).expect("citations"),
        recorded(unreachable.clone())
    );

    let page = |page: u32| json!([{"slot": "deck", "locator": {"page": page}, "quote": null}]);
    let whole = json!([{"slot": "deck", "locator": null, "quote": null}]);
    let none = json!([]);
    let cases = [
        (
            "passed",
            json!([]),
            RequirementOutcome::Passed,
            "judged",
            none.clone(),
            none.clone(),
        ),
        (
            "passed",
            page(3),
            RequirementOutcome::Passed,
            "judged",
            page(3),
            none.clone(),
        ),
        (
            "passed",
            whole,
            RequirementOutcome::Passed,
            "judged",
            json!([{"slot": "deck"}]),
            none.clone(),
        ),
        (
            "failed",
            json!([]),
            RequirementOutcome::Failed,
            "judged",
            none.clone(),
            none.clone(),
        ),
        (
            "inconclusive",
            json!([]),
            RequirementOutcome::Inconclusive,
            "judged",
            none.clone(),
            none.clone(),
        ),
        (
            "passed",
            unreachable,
            RequirementOutcome::Inconclusive,
            "provider failure SKALD_PROVIDERS_400_BAD_REQUEST",
            none.clone(),
            none.clone(),
        ),
        (
            "passed",
            page(9),
            RequirementOutcome::Passed,
            "judged",
            none.clone(),
            json!([{"citation": page(9)[0], "reason": "slot deck has no such location"}]),
        ),
    ];
    for (outcome, citations, expected, reason, accepted, rejected) in cases {
        // A rejected citation is judged as answered: one iteration leaves
        // no correction turn.
        let judge = if rejected == none {
            named_judge(json!("verdict"))
        } else {
            once(named_judge(json!("verdict")))
        };
        let spec: wyrd_spec::card::verifier::VerifierSpec = serde_json::from_value(json!({
            "inputs": {"deck": {"type": "json"}, "policy": {"type": "json"}},
            "requirements": [{"id": "grounded", "statement": "Grounded", "check": {
                "kind": "agent", "agent": judge.agent,
                "inputs": {"response": "inputs.deck"}}}]
        }))
        .expect("Verifier");
        spec.validate().expect("valid Verifier");
        let executor = Arc::new(executor(vec![answer(outcome, &citations)]));
        let engine = vala_verify_eval::VerificationGraph::new(
            Arc::clone(&executor) as Arc<dyn ActionExecutor>,
            executor as Arc<dyn CheckExecutor>,
            Arc::new(vala_verify_eval::InMemoryTraceSource::new()),
            std::num::NonZeroUsize::new(1).expect("positive"),
        )
        .with_evidence(Arc::new(PinnedDeck));
        let json = |value: Value| InputDeclaration::Json { value };
        let executed = engine
            .run(
                Arc::new(spec),
                BTreeMap::from([
                    (
                        SlotName::new("deck").expect("slot"),
                        json(json!("deck text")),
                    ),
                    (SlotName::new("policy").expect("slot"), json(json!({}))),
                ]),
                Instant::now() + Duration::from_secs(60),
            )
            .await
            .expect("the execution settles");
        let result = &executed.requirements[0].result;
        assert_eq!(result.outcome, expected, "{outcome} {citations}");
        assert_eq!(result.reason, reason, "{outcome} {citations}");
        assert_eq!(
            serde_json::to_value(&result.citations).expect("citations"),
            recorded(accepted),
            "{outcome} {citations}"
        );
        assert_eq!(
            serde_json::to_value(&result.rejected_citations).expect("rejected"),
            recorded(rejected),
            "{outcome} {citations}"
        );
    }
}

/// A benchmark-recorded Agent check times each of its phases once into
/// [`AGENT_PHASE_DURATION_SECONDS`].
///
/// # Panics
/// Panics when the check fails or a phase is missing or counted twice.
#[tokio::test(flavor = "multi_thread")]
async fn benchmark_check_agent_times_each_phase() {
    wyrd_benchmark::install().expect("the only recorder");
    let pinned = executor(vec![openai_text_response(
        &json!({"outcome": "passed", "reason": "grounded", "citations": [{"slot": "deck", "locator": {"page": 3}, "quote": null}]})
            .to_string(),
    )])
    .with_evidence(Arc::new(PinnedDeck));
    check(
        &pinned,
        &agent(verdict_prompt(), &[]),
        from_deck(json!("deck text")),
    )
    .await
    .expect("the check runs");
    let metrics = wyrd_benchmark::snapshot().metrics;
    for phase in ["resolve", "bind", "run", "verdict"] {
        let series = metrics
            .iter()
            .find(|metric| metric.matches(AGENT_PHASE_DURATION_SECONDS, &[("phase", phase)]))
            .unwrap_or_else(|| panic!("no {phase} phase: {metrics:?}"));
        assert!(
            matches!(series.value, MetricValue::Histogram { count: 1, .. }),
            "{phase}: {series:?}"
        );
    }
}

/// A check Agent's answer must satisfy its whole declared `verdict` format:
/// valid custom data, including exactly 65,536 compact bytes of escaped
/// UTF-8 text or of a wide array, 16 nested containers, and failed
/// judgments, is kept; missing, wrong, null, or undeclared data, one byte
/// past either size boundary, 17 containers, and unknown envelope members
/// are terminal without echoing the answer on a one-iteration budget; the
/// plain format refuses any data; and a citation-less pass stays passed.
///
/// # Panics
/// Panics when an invalid answer is accepted, a valid one is refused, or a
/// refusal echoes the answer.
#[tokio::test(flavor = "multi_thread")]
async fn check_agent_validates_custom_data() {
    let data = json!({"type": "object", "properties": {"score": {"type": "number"}, "note": {"type": "string"}, "tree": {}},
        "required": ["score", "note"], "additionalProperties": false});
    let custom = once(named_judge(json!({"kind": "verdict", "data": data})));
    let cited = json!([{"slot": "deck", "locator": {"page": 3}, "quote": null}]);
    let answer = |outcome: &str, extra: Value| {
        let mut body = json!({"outcome": outcome, "reason": "judged", "citations": cited});
        body.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        openai_text_response(&body.to_string())
    };
    let deep = |containers: usize| {
        let mut tree = json!(1);
        for _ in 1..containers {
            tree = json!([tree]);
        }
        tree
    };
    // {"score":1,"note":""} is 21 compact bytes; 32,000 two-byte characters,
    // the escaped newline and quote (2 bytes each), and the escaped U+0001
    // (6 bytes) leave 1,505. {"score":1,"note":"","tree":[]} is 31 bytes, and
    // 32,753 one-digit items with their commas take the remaining 65,505.
    let utf8 = format!("{}\n\"\u{1}", "é".repeat(32_000));
    let text =
        |pad: usize| json!({"data": {"score": 1, "note": format!("{utf8}{}", "x".repeat(pad))}});
    let wide = |last: u8| {
        let mut tree = vec![0; 32_752];
        tree.push(last);
        json!({"data": {"score": 1, "note": "", "tree": tree}})
    };
    let bytes = |extra: &Value| serde_json::to_vec(&extra["data"]).expect("json").len();
    let (exact_text, over_text) = (text(1_505), text(1_506));
    let (exact_wide, over_wide) = (wide(0), wide(10));
    for (extra, expected) in [
        (&exact_text, 65_536),
        (&over_text, 65_537),
        (&exact_wide, 65_536),
        (&over_wide, 65_537),
    ] {
        assert_eq!(bytes(extra), expected, "boundary fixture size");
    }
    let accepted = [
        (
            "passed",
            json!({"data": {"score": 0.92, "note": "information_disclosure"}}),
        ),
        (
            "failed",
            json!({"data": {"score": 0.1, "note": "\u{1}\n\"quoted\""}}),
        ),
        ("failed", exact_text),
        ("failed", exact_wide),
        (
            "failed",
            json!({"data": {"score": 1, "note": "", "tree": deep(16)}}),
        ),
    ];
    for (outcome, extra) in accepted {
        let executor =
            executor(vec![answer(outcome, extra.clone())]).with_evidence(Arc::new(PinnedDeck));
        let output = check(&executor, &custom, from_deck(json!("x")))
            .await
            .unwrap_or_else(|error| panic!("{outcome}: {error}"));
        assert_eq!(
            serde_json::to_value(&output.verdict.data).expect("data"),
            extra["data"]
        );
    }

    let secret = "s3cr3t-payload";
    let refused = [
        json!({}),
        json!({"data": null}),
        json!({"data": {"score": secret, "note": secret}}),
        json!({"data": {"score": 1}}),
        json!({"data": {"score": 1, "note": secret, "extra": secret}}),
        json!({"data": {"score": 1, "note": secret}, "confidence": secret}),
        over_text,
        over_wide,
        json!({"data": {"score": 1, "note": secret, "tree": deep(17)}}),
    ];
    for extra in refused {
        let executor =
            executor(vec![answer("passed", extra.clone())]).with_evidence(Arc::new(PinnedDeck));
        match check(&executor, &custom, from_deck(json!("x"))).await {
            Err(BlockError::Terminal { reason }) => {
                assert!(
                    !reason.contains(secret),
                    "{extra}: the refusal echoes the answer: {reason}"
                );
            }
            other => panic!("{extra}: expected a terminal refusal, got {other:?}"),
        }
    }

    for format in [json!("verdict"), json!({"kind": "verdict"})] {
        let plain = once(named_judge(format.clone()));
        let executor = executor(vec![
            answer("failed", json!({})),
            answer("failed", json!({"data": {"score": 1}})),
            answer("passed", json!({"citations": []})),
        ])
        .with_evidence(Arc::new(PinnedDeck));
        let output = check(&executor, &plain, from_deck(json!("x")))
            .await
            .expect("plain Verdict");
        assert_eq!(output.verdict.outcome, VerificationVerdict::Failed);
        assert_eq!(output.verdict.data, None);
        assert!(
            matches!(
                check(&executor, &plain, from_deck(json!("x"))).await,
                Err(BlockError::Terminal { .. })
            ),
            "{format}: the plain format refuses data"
        );
        let uncited = check(&executor, &plain, from_deck(json!("x")))
            .await
            .expect("uncited pass");
        assert_eq!(
            uncited.verdict.outcome,
            VerificationVerdict::Passed,
            "{format}"
        );
    }

    let rooted = once(named_judge(
        json!({"kind": "verdict", "data": {"type": "object",
        "required": ["reason", "copy", "pair"],
        "properties": {"reason": {"type": "integer"}, "copy": {"$ref": "#/properties/reason"},
            "pair": {"type": "array", "prefixItems": [{"type": "string"}, {"type": "integer"}]}}}}),
    ));
    let good = json!({"reason": 1, "copy": 2, "pair": ["a", 1]});
    let executor = executor(vec![
        answer("passed", json!({"data": good})),
        answer(
            "passed",
            json!({"data": {"reason": 1, "copy": "wrong", "pair": ["a", 1]}}),
        ),
        answer(
            "passed",
            json!({"data": {"reason": 1, "copy": 2, "pair": [1, "a"]}}),
        ),
    ])
    .with_evidence(Arc::new(PinnedDeck));
    let output = check(&executor, &rooted, from_deck(json!("x")))
        .await
        .expect("data refs resolve against the data schema");
    assert_eq!(
        serde_json::to_value(&output.verdict.data).expect("data"),
        good
    );
    for _ in 0..2 {
        assert!(
            matches!(
                check(&executor, &rooted, from_deck(json!("x"))).await,
                Err(BlockError::Terminal { .. })
            ),
            "data violating its own refs or prefixItems is refused"
        );
    }
}

/// A check Agent answer outside the Verdict schema exhausts a one-iteration
/// budget terminally, with the stable code and no answer content.
///
/// # Panics
/// Panics when the answer is accepted, retryable, or echoed.
#[tokio::test(flavor = "multi_thread")]
async fn check_agent_rejects_non_verdict() {
    let executor = executor(vec![openai_text_response(
        r#"{"outcome": "s3cr3t", "s3cr3t-key": {"nested": "s3cr3t"}}"#,
    )]);
    let error = check(
        &executor,
        &once(named_judge(json!("verdict"))),
        input("response", json!("ok")),
    )
    .await
    .expect_err("the answer is not a Verdict");
    let BlockError::Terminal { reason } = &error else {
        panic!("expected terminal, got {error}");
    };
    assert!(
        reason.starts_with("WYRD_AGENT_422_STRUCTURED_INVALID: "),
        "{reason}"
    );
    assert!(!reason.contains("s3cr3t"), "{reason}");
}

/// A check Agent whose provider refuses without an answer is terminal with
/// the stable code after one call, though budget and a valid Verdict remain.
///
/// # Panics
/// Panics when the refusal is repaired, accepted, or echoed.
#[tokio::test(flavor = "multi_thread")]
async fn check_agent_refusal_is_not_repaired() {
    let mut refusal = openai_text_response("");
    if let ProviderResponse::OpenAiChatCompletion(response) = &mut refusal {
        response.choices[0].message.content = None;
        response.choices[0].message.refusal = Some("s3cr3t".to_owned());
    }
    let valid = openai_text_response(
        &json!({"outcome": "passed", "reason": "r", "citations": []}).to_string(),
    );
    let (executor, provider) = recording(vec![refusal, valid]);
    let error = check(
        &executor,
        &named_judge(json!("verdict")),
        input("response", json!("ok")),
    )
    .await
    .expect_err("a refusal is inconclusive");
    let BlockError::Terminal { reason } = &error else {
        panic!("expected terminal, got {error}");
    };
    assert!(
        reason.starts_with("WYRD_AGENT_422_STRUCTURED_INVALID: "),
        "{reason}"
    );
    assert!(!reason.contains("s3cr3t"), "{reason}");
    assert_eq!(provider.requests.lock().expect("unpoisoned").len(), 1);
}

/// The citation-slot `enum` one recorded OpenAI chat request sends, null
/// when the slots are unrestricted.
///
/// # Panics
/// Panics when the request carries no JSON schema response format.
fn sent_slots(request: &ProviderRequest) -> Value {
    let body = serde_json::to_value(request).expect("request serializes");
    body["body"]["response_format"]["json_schema"]["schema"]["$defs"]["SlotName"]["enum"].clone()
}

/// A check's provider request admits exactly the invocation's reachable
/// slots, so a prefixed slot is repaired before judgment; concurrent calls
/// keep distinct restrictions, the Agent Card is untouched, and a call with
/// no reachable source sends the unrestricted slot definition.
///
/// # Panics
/// Panics when a request's slots differ from its call's, the wrong slot is
/// not repaired, or the Card changes.
#[tokio::test(flavor = "multi_thread")]
async fn check_agent_narrows_citation_slots_per_call() {
    let verdict = |slot: &str| {
        openai_text_response(
            &json!({"outcome": "passed", "reason": "r", "citations": [{"slot": slot, "locator": {"page": 3}, "quote": null}]})
                .to_string(),
        )
    };
    let judge = named_judge(json!("verdict"));
    let card = serde_json::to_value(&judge.agent).expect("card");
    let (executor, provider) = recording(vec![verdict("inputs.deck"), verdict("deck")]);
    let output = check(&executor, &judge, sourced("x", &["deck"]))
        .await
        .expect("the repaired check runs");
    assert_eq!(output.verdict.outcome, VerificationVerdict::Passed);
    let requests = provider.requests.lock().expect("unpoisoned").clone();
    assert_eq!(requests.len(), 2, "one repair");
    for request in &requests {
        assert_eq!(sent_slots(request), json!(["deck"]));
    }
    assert!(
        serde_json::to_string(&requests[1])
            .expect("serializes")
            .contains("was not accepted"),
        "the repair turn reaches the provider"
    );

    let (executor, provider) = recording(vec![verdict("deck"), verdict("deck"), verdict("deck")]);
    let (first, second) = tokio::join!(
        check(&executor, &judge, sourced("call-a", &["deck"])),
        check(&executor, &judge, sourced("call-b", &["deck", "policy"])),
    );
    first.expect("first check");
    second.expect("second check");
    check(&executor, &once(judge.clone()), sourced("call-c", &[]))
        .await
        .expect("unsourced check");
    for request in provider.requests.lock().expect("unpoisoned").iter() {
        let text = serde_json::to_string(request).expect("serializes");
        let expected = if text.contains("call-a") {
            json!(["deck"])
        } else if text.contains("call-b") {
            json!(["deck", "policy"])
        } else {
            Value::Null
        };
        assert_eq!(sent_slots(request), expected, "{text}");
    }
    assert_eq!(serde_json::to_value(&judge.agent).expect("card"), card);
}

/// A check Agent reads its workspace through its declared tools, and a
/// citation into a slot reachable only through that workspace survives.
///
/// # Panics
/// Panics when the check is refused or the workspace citation is dropped.
#[tokio::test(flavor = "multi_thread")]
async fn check_agent_reads_its_workspace_through_declared_tools() {
    let executor = executor(vec![
        read_call(),
        openai_text_response(
            &json!({"outcome": "passed", "reason": "read", "citations": [{"slot": "deck", "locator": {"page": 3}, "quote": null}]})
                .to_string(),
        ),
    ])
    .with_toolset(Arc::new(FixedToolset))
    .with_evidence(Arc::new(PinnedDeck));
    let id = tid("grounded");
    let block = Check::Agent(agent(verdict_prompt(), &["fs.read"]).into());
    let calls = ToolCallsOwner::default();
    let output = CheckExecutor::execute(
        &executor,
        BlockCall {
            id: &id,
            position: Position::VerifierCheck,
            block: &block,
            inputs: input("response", json!("ok")),
            workspace: BTreeMap::from([(
                "/inputs/report.txt".to_owned(),
                CallInput {
                    value: CallValue::Json(json!("report").into()),
                    sources: BTreeSet::from([SlotName::new("deck").expect("slot")]),
                },
            )]),
            deadline: Instant::now() + Duration::from_secs(30),
            attempt: 1,
            item_index: None,
            iteration_index: None,
            tool_calls: calls.handle(),
        },
    )
    .await;
    calls.settle().await;
    let output = output.expect("the check runs");
    assert_eq!(output.verdict.outcome, VerificationVerdict::Passed);
    assert_eq!(output.verdict.citations.len(), 1);
}
