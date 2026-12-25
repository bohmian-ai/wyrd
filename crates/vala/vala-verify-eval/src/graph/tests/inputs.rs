//! Evidence conformance, deterministic judgments and the `decide` rule.

use super::*;

/// A no-step Verifier judges declared inputs: a failed assertion is a
/// normal result with its actual value, an incomparable value is
/// inconclusive rather than failed, and trace checks read declared trace
/// evidence, including a trace that cannot be found.
///
/// # Panics
/// Panics when an outcome, actual value, or verdict differs.
#[tokio::test(start_paused = true)]
async fn no_step_verifier_judges_inputs_and_traces() {
    let trace = TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").expect("trace");
    let absent = TraceId::from_hex("1af7651916cd43dd8448eb211c80319c").expect("trace");
    let traces = InMemoryTraceSource::new();
    traces
        .insert(
            trace,
            vec![span(
                trace,
                SpanId::from_hex("b7ad6b7169203331").expect("span id"),
                "retrieve",
            )],
        )
        .await;
    let assert = |path: &str, operator: &str, expected: Value| json!({"kind": "assert", "path": path, "operator": operator, "expected": expected});
    let trace_check = |slot: &str, expected: &str| json!({"kind": "trace", "on": format!("inputs.{slot}"), "span_selector": "$.spans[0].name", "operator": "equals", "expected": expected});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "trace": {"type": "trace"}, "lost": {"type": "trace"}},
        "requirements": [
            {"id": "no-guarantee", "statement": "No guarantees", "check": assert("inputs.answer.text", "not_contains", json!("guaranteed refund"))},
            {"id": "short", "statement": "Short", "check": assert("inputs.answer.words", "less_than", json!(10))},
            {"id": "typed", "statement": "Typed", "check": assert("inputs.answer.text", "greater_than", json!(1))},
            {"id": "retrieved", "statement": "Retrieved", "check": trace_check("trace", "retrieve")},
            {"id": "ranked", "statement": "Ranked", "check": trace_check("trace", "rank")},
            {"id": "lost", "statement": "Lost", "check": trace_check("lost", "retrieve")}
        ]
    }));
    let script = Arc::new(Script::default());
    let evidence = BTreeMap::from([
        (
            SlotName::new("answer").expect("slot"),
            InputDeclaration::Json {
                value: json!({"text": "A guaranteed refund applies.", "words": 4}),
            },
        ),
        (
            SlotName::new("trace").expect("slot"),
            InputDeclaration::Trace { trace_id: trace },
        ),
        (
            SlotName::new("lost").expect("slot"),
            InputDeclaration::Trace { trace_id: absent },
        ),
    ]);
    let outcome = engine(&script, traces, 4)
        .run(
            Arc::clone(&spec),
            evidence.clone(),
            Instant::now() + Duration::from_secs(60),
        )
        .await
        .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("no-guarantee", RequirementOutcome::Failed),
            ("short", RequirementOutcome::Passed),
            ("typed", RequirementOutcome::Inconclusive),
            ("retrieved", RequirementOutcome::Passed),
            ("ranked", RequirementOutcome::Failed),
            ("lost", RequirementOutcome::Inconclusive),
        ])
    );
    let failed = requirement(&outcome, "no-guarantee");
    assert_eq!(failed.actual, Some(json!("A guaranteed refund applies.")));
    assert_eq!(
        recorded(&outcome, "no-guarantee").check,
        spec.requirements[0].check
    );
    assert!(requirement(&outcome, "lost").reason.contains("not found"));
    assert_eq!(outcome.verdict, VerificationVerdict::Failed);
    assert_eq!(outcome.evidence, evidence);
    assert!(outcome.steps.is_empty());
    assert!(
        script.calls().is_empty(),
        "deterministic checks call no executor"
    );
}

/// Context capture applies the existing rule to actual values: `hash`
/// stores the digest and `redact` stores nothing, without changing outcomes.
/// A hashed digest is the SHA-256 of exactly the compact `serde_json` bytes,
/// pinned against hand-written bytes for nested, escaped and Unicode values.
///
/// # Panics
/// Panics when a captured actual value differs.
#[tokio::test(start_paused = true)]
async fn context_capture_hashes_or_redacts_actual_values() {
    use sha2::Digest as _;

    let script = Arc::new(Script::default());
    for (capture, expected) in [
        (
            "hash",
            Some(Value::String(
                capture_actual(
                    Some(std::borrow::Cow::Owned(json!(4))),
                    ContextCapture::Hash,
                )
                .expect("hash")
                .and_then(|v| v.as_str().map(str::to_owned))
                .expect("digest"),
            )),
        ),
        ("redact", None),
    ] {
        let spec = verifier(json!({
            "inputs": {"answer": {"type": "json"}},
            "requirements": [{"id": "count", "statement": "Count", "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 4}}],
            "context_capture": capture
        }));
        let outcome = run(
            &engine(&script, InMemoryTraceSource::new(), 1),
            &spec,
            json!({"answer": 4}),
        )
        .await
        .expect("outcome");
        assert_eq!(outcome.verdict, VerificationVerdict::Passed);
        assert_eq!(requirement(&outcome, "count").actual, expected, "{capture}");
    }

    // Digests of the compact serde_json bytes, written out by hand: member
    // order as parsed, `"`, `\\`, newline and control escapes, and raw UTF-8.
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [{"id": "count", "statement": "Count", "check": {"kind": "assert", "path": "inputs.answer", "operator": "is_not_null"}}],
        "context_capture": "hash"
    }));
    let answer: Value = serde_json::from_str(
        r#"{"z":[1,-2.5,true,null,{"y":{}}],"a":"\u00e9 \u2603 \"q\" \\ \n \u0001"}"#,
    )
    .expect("answer");
    for (answer, bytes) in [
        (
            answer,
            "{\"z\":[1,-2.5,true,null,{\"y\":{}}],\"a\":\"\u{e9} \u{2603} \\\"q\\\" \\\\ \\n \\u0001\"}",
        ),
        (json!("\u{1f980}"), "\"\u{1f980}\""),
    ] {
        let outcome = run(
            &engine(&script, InMemoryTraceSource::new(), 1),
            &spec,
            json!({"answer": answer}),
        )
        .await
        .expect("outcome");
        let digest = format!("{:x}", sha2::Sha256::digest(bytes.as_bytes()));
        assert_eq!(
            requirement(&outcome, "count").actual,
            Some(Value::String(digest)),
            "{bytes}"
        );
    }
}

/// Each selector compares every wildcard match of a step output or input; an
/// empty selection is inconclusive `empty_selection` in step and inline
/// requirements alike, and a failing element fails the requirement.
///
/// # Panics
/// Panics when an `each` outcome differs.
#[tokio::test(start_paused = true)]
async fn each_assertion_compares_every_wildcard_match() {
    let each = |id: &str| json!({"id": format!("{id}-ok"), "statement": "No cell errors", "check": {"kind": "assert", "each": format!("steps.{id}.output.sheets[*].cells[*].error"), "operator": "is_null"}});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "requirements": [{"id": "inline-ok", "statement": "No item errors", "check": {"kind": "assert", "each": "inputs.answer.items[*].error", "operator": "is_null"}}],
        "steps": [
            {"id": "clean", "action": code_action(json!({"x": "inputs.answer"})), "requirements": [each("clean")]},
            {"id": "broken", "action": code_action(json!({"x": "inputs.answer"})), "requirements": [each("broken")]},
            {"id": "empty", "action": code_action(json!({"x": "inputs.answer"})), "requirements": [each("empty")]}
        ]
    }));
    let sheets = |errors: Value| json!({"sheets": [{"cells": errors}]});
    let script = Arc::new(Script {
        actions: HashMap::from([
            (
                "clean",
                Behavior::Attempts(
                    Vec::new(),
                    sheets(json!([{"error": null}, {"error": null}])),
                ),
            ),
            (
                "broken",
                Behavior::Attempts(
                    Vec::new(),
                    sheets(json!([{"error": null}, {"error": "#REF!"}])),
                ),
            ),
            (
                "empty",
                Behavior::Attempts(Vec::new(), json!({"sheets": []})),
            ),
        ]),
        ..Script::default()
    });
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"items": []}}),
    )
    .await
    .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("inline-ok", RequirementOutcome::Inconclusive),
            ("clean-ok", RequirementOutcome::Passed),
            ("broken-ok", RequirementOutcome::Failed),
            ("empty-ok", RequirementOutcome::Inconclusive),
        ])
    );
    for id in ["inline-ok", "empty-ok"] {
        assert_eq!(requirement(&outcome, id).reason, "empty_selection");
    }
}

/// Omitted evidence stays missing, never `null`: an assertion on an omitted
/// slot or its child, an action binding it, a `when` condition reading it,
/// and a trace check on an omitted trace are inconclusive, never passed or
/// intentionally skipped, and an absent output field is missing too. An
/// independent supplied-input check still runs and passes, and the overall
/// verdict aggregates as before.
///
/// # Panics
/// Panics when an outcome, reason, call, or verdict differs.
#[tokio::test(start_paused = true)]
async fn missing_evidence_is_inconclusive_never_null() {
    let assert = |id: &str, path: &str, operator: &str| json!({"id": id, "statement": id, "check": {"kind": "assert", "path": path, "operator": operator}});
    let spec = verifier(json!({
        "inputs": {"answer": {"type": "json"}, "note": {"type": "json"}, "policy": {"type": "media", "formats": ["pdf"]}, "trace": {"type": "trace"}},
        "steps": [
            {"id": "pages", "action": {"kind": "extract", "from": "inputs.policy"},
             "requirements": [assert("has-pages", "steps.pages.output.pages", "is_not_null")]},
            {"id": "reads-note", "action": code_action(json!({"note": "inputs.note"})),
             "requirements": [assert("note-read", "steps.reads-note.output", "is_not_null")]},
            {"id": "gated", "when": {"path": "inputs.note", "operator": "is_null"},
             "action": code_action(json!({"x": "inputs.answer"})),
             "requirements": [assert("gated-ran", "inputs.answer", "is_not_null")]}
        ],
        "requirements": [
            assert("no-note", "inputs.note", "is_null"),
            assert("note-text", "inputs.note.text", "is_null"),
            assert("absent-field", "inputs.answer.missing", "is_null"),
            {"id": "no-call", "statement": "no-call", "check": {"kind": "trace", "on": "inputs.trace", "span_selector": "$.spans[?(@.name == 'call')]", "operator": "is_empty"}},
            assert("present", "inputs.answer.text", "is_not_null")
        ]
    }));
    let script = Arc::new(Script::default());
    let outcome = run(
        &engine(&script, InMemoryTraceSource::new(), 4),
        &spec,
        json!({"answer": {"text": "hi"}}),
    )
    .await
    .expect("omission is not a refusal");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([
            ("has-pages", RequirementOutcome::Inconclusive),
            ("note-read", RequirementOutcome::Inconclusive),
            ("gated-ran", RequirementOutcome::Inconclusive),
            ("no-note", RequirementOutcome::Inconclusive),
            ("note-text", RequirementOutcome::Inconclusive),
            ("absent-field", RequirementOutcome::Inconclusive),
            ("no-call", RequirementOutcome::Inconclusive),
            ("present", RequirementOutcome::Passed),
        ])
    );
    for (id, slot) in [
        ("pages", "policy"),
        ("reads-note", "note"),
        ("gated", "note"),
    ] {
        assert!(
            step(&outcome, id)
                .reason
                .as_deref()
                .is_some_and(|r| r.contains(&format!("`{slot}` was not supplied"))),
            "{id}: {:?}",
            step(&outcome, id).reason
        );
    }
    assert!(
        script.calls().is_empty(),
        "no block runs on missing evidence: {:?}",
        script.calls()
    );
    assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
}

/// Supplied evidence that does not conform to its declared slot is refused
/// before any block runs: an undeclared slot, a declaration of another kind,
/// a JSON value violating its slot schema, a file in an unaccepted format,
/// and a file above its slot's `max_bytes`. Conforming evidence runs.
///
/// # Panics
/// Panics when nonconforming evidence is not refused with the expected
/// error, a block runs for it, or the conforming control does not pass.
#[tokio::test(start_paused = true)]
async fn nonconforming_evidence_is_refused_before_any_block() {
    let spec = verifier(json!({
        "inputs": {
            "x": {"type": "json", "schema": {"type": "integer"}},
            "policy": {"type": "media", "formats": ["pdf"], "max_bytes": 10}
        },
        "steps": [{"id": "draft", "action": code_action(json!({"x": "inputs.x"}))}],
        "requirements": [{"id": "x", "statement": "x", "check": {"kind": "assert", "path": "inputs.x", "operator": "is_not_null"}}]
    }));
    let file = |format: &str, size_bytes: u64| InputDeclaration::File {
        sha256: wyrd_spec::auth::Sha256Hex::digest(b"policy"),
        size_bytes,
        format: format.parse().expect("format"),
        filename: None,
    };
    let json_input = |value: Value| InputDeclaration::Json { value };
    let slot = |name: &str| SlotName::new(name).expect("slot");
    let cases = [
        (
            vec![("x", json_input(json!(1))), ("extra", json_input(json!(1)))],
            "declares no such input",
            false,
        ),
        (
            vec![(
                "x",
                InputDeclaration::Trace {
                    trace_id: TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").expect("trace"),
                },
            )],
            "not the slot's kind",
            false,
        ),
        (
            vec![("x", json_input(json!("one")))],
            "violates the slot schema",
            false,
        ),
        (
            vec![("x", json_input(json!(1))), ("policy", file("png", 5))],
            "does not accept",
            false,
        ),
        (
            vec![("x", json_input(json!(1))), ("policy", file("pdf", 11))],
            "10-byte limit",
            true,
        ),
    ];
    for (inputs, expected, too_large) in cases {
        let script = Arc::new(Script::default());
        let evidence = inputs
            .into_iter()
            .map(|(name, declaration)| (slot(name), declaration))
            .collect();
        let refused = engine(&script, InMemoryTraceSource::new(), 1)
            .run(
                Arc::clone(&spec),
                evidence,
                Instant::now() + Duration::from_secs(60),
            )
            .await;
        let ((Err(EngineError::InputInvalid(reason)), false)
        | (Err(EngineError::InputTooLarge(reason)), true)) = (&refused, too_large)
        else {
            panic!("expected a refusal containing {expected:?}: {refused:?}")
        };
        assert!(reason.contains(expected), "{reason}");
        assert!(
            script.calls().is_empty(),
            "no block ran: {:?}",
            script.calls()
        );
    }

    let script = Arc::new(Script::default());
    let outcome = engine(&script, InMemoryTraceSource::new(), 1)
        .run(
            Arc::clone(&spec),
            BTreeMap::from([
                (slot("x"), json_input(json!(1))),
                (slot("policy"), file("pdf", 10)),
            ]),
            Instant::now() + Duration::from_secs(60),
        )
        .await
        .expect("conforming evidence runs");
    assert_eq!(outcome.verdict, VerificationVerdict::Passed);
}

/// A supplied `null` is admitted or refused by the slot's schema alone: a
/// schema admitting `null` passes it through as `null`, and one rejecting
/// `null` refuses it before any block runs.
///
/// # Panics
/// Panics when a null-admitting slot refuses `null`, a null-rejecting one
/// admits it, or an admitted `null` does not read as `null`.
#[tokio::test(start_paused = true)]
async fn supplied_null_follows_the_slot_schema() {
    let spec = verifier(json!({
        "inputs": {
            "nullable": {"type": "json", "schema": {"type": ["object", "null"]}},
            "strict": {"type": "json", "schema": {"type": "object"}},
        },
        "requirements": [
            {"id": "nullable", "statement": "n", "check": {"kind": "assert", "path": "inputs.nullable", "operator": "is_null"}},
        ]
    }));
    let script = Arc::new(Script::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let admitted = run(&engine, &spec, json!({"nullable": null}))
        .await
        .expect("a null-admitting slot admits null");
    assert_eq!(admitted.verdict, VerificationVerdict::Passed);
    let refused = run(&engine, &spec, json!({"strict": null})).await;
    assert!(
        matches!(&refused, Err(EngineError::InputInvalid(reason)) if reason.contains("strict")),
        "{refused:?}"
    );
    assert!(
        script.calls().is_empty(),
        "no block ran: {:?}",
        script.calls()
    );
}

/// No requirements, or only not-applicable ones, is inconclusive.
///
/// # Panics
/// Panics when an empty or all-skipped Verifier does not stay inconclusive.
#[tokio::test(start_paused = true)]
async fn empty_and_all_skipped_verifiers_are_inconclusive() {
    let script = Arc::new(Script::default());
    let engine = engine(&script, InMemoryTraceSource::new(), 1);
    let empty = run(&engine, &verifier(json!({})), json!({}))
        .await
        .expect("outcome");
    assert_eq!(empty.verdict, VerificationVerdict::Inconclusive);
    let skipped = verifier(json!({
        "inputs": {"answer": {"type": "json"}},
        "steps": [{"id": "never", "when": {"path": "inputs.answer", "operator": "equals", "expected": 2},
                   "action": code_action(json!({"x": "inputs.answer"})),
                   "requirements": [{"id": "r", "statement": "r", "check": {"kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": 1}}]}]
    }));
    let outcome = run(&engine, &skipped, json!({"answer": 1}))
        .await
        .expect("outcome");
    assert_eq!(
        outcomes(&outcome),
        BTreeMap::from([("r", RequirementOutcome::NotApplicable)])
    );
    assert_eq!(outcome.verdict, VerificationVerdict::Inconclusive);
}

/// `all` and `pass_rate` count each applicable verdict once, keep
/// inconclusive results in the pass-rate denominator, and treat the
/// threshold as inclusive.
///
/// # Panics
/// Panics when a rollup differs from the approved rule.
#[test]
fn decide_rules_count_inconclusive_requirements() {
    use RequirementOutcome::{Failed as F, Inconclusive as I, NotApplicable as N, Passed as P};
    use VerificationVerdict::{Failed, Inconclusive, Passed};
    let rate = |threshold| Decide::PassRate { threshold };
    let mut one_of_ten = vec![P];
    one_of_ten.extend([I; 9]);
    for (rule, outcomes, expected) in [
        (Decide::All, vec![P, P, N], Passed),
        (Decide::All, vec![P, I, N], Inconclusive),
        (Decide::All, vec![P, I, F], Failed),
        (Decide::All, vec![N, N], Inconclusive),
        (Decide::All, vec![], Inconclusive),
        (rate(0.75), vec![P, P, P, F], Passed),
        (rate(0.75), vec![P, P, F, F], Failed),
        (rate(0.75), vec![P, P, I, F], Inconclusive),
        (rate(0.5), vec![P, F, N, N], Passed),
        (rate(1.0), vec![P, P, N], Passed),
        (rate(0.5), one_of_ten.clone(), Inconclusive),
        (rate(0.1), one_of_ten, Passed),
        (rate(0.5), vec![N], Inconclusive),
    ] {
        assert_eq!(
            decide(rule, outcomes.clone().into_iter()),
            expected,
            "{rule:?} {outcomes:?}"
        );
    }
}
