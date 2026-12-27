//! Wire round trips and refusals for the Verifier execution contracts.

use serde_json::json;

use super::*;

/// A step that captured `null` keeps it: only an omitted output means
/// nothing was captured, and each form reads back as itself.
///
/// # Panics
/// Panics when a captured `null` reads as no output or either form does
/// not round-trip.
#[test]
fn a_captured_null_output_is_not_a_missing_output() {
    let step = |output: Option<Value>| StepResult {
        id: TaskId::new("none").expect("step id"),
        status: StepStatus::Succeeded,
        output,
        attempts: 1,
        duration_ms: 0,
        reason: None,
        provenance: None,
        tool_calls: Vec::new(),
    };
    for (output, wire) in [
        (
            Some(Value::Null),
            json!({"id": "none", "status": "succeeded", "output": null, "attempts": 1, "duration_ms": 0}),
        ),
        (
            None,
            json!({"id": "none", "status": "succeeded", "attempts": 1, "duration_ms": 0}),
        ),
    ] {
        let written = serde_json::to_value(step(output.clone())).expect("a step serializes");
        assert_eq!(written, wire);
        let read: StepResult = serde_json::from_value(wire).expect("a step decodes");
        assert_eq!(read.output, output);
    }
}

/// A requirement that compared `null` keeps it, alone and inside the
/// details that flatten it: only an omitted actual value means none was
/// captured, and each form reads back as itself.
///
/// # Panics
/// Panics when a compared `null` reads as no value or either form does
/// not round-trip.
#[test]
fn a_compared_null_is_not_a_missing_actual_value() {
    let absent =
        json!({"id": "none", "statement": "It is null.", "outcome": "passed", "reason": "equal"});
    let mut null = absent.clone();
    null["actual"] = Value::Null;
    for (wire, actual) in [(null, Some(Value::Null)), (absent, None)] {
        let read: RequirementResult =
            serde_json::from_value(wire.clone()).expect("a requirement decodes");
        assert_eq!(read.actual, actual);
        let written = serde_json::to_value(&read).expect("a requirement serializes");
        assert_eq!(written, wire);

        let mut details = wire;
        details["check"] =
            json!({"kind": "assert", "path": "inputs.answer", "operator": "is_null"});
        let read: RequirementDetails =
            serde_json::from_value(details.clone()).expect("the details decode");
        assert_eq!(read.result.actual, actual);
        let written = serde_json::to_value(&read).expect("the details serialize");
        assert_eq!(written.get("actual"), details.get("actual"));
    }
}

/// Exactly one verdict predicate holds for each verdict.
///
/// # Panics
/// Panics when a result does not decode or a predicate disagrees with
/// its verdict.
#[test]
fn verdict_predicates_match_the_verdict() {
    for (verdict, expected) in [
        ("passed", [true, false, false]),
        ("failed", [false, true, false]),
        ("inconclusive", [false, false, true]),
    ] {
        let result: VerificationResult = serde_json::from_value(json!({
            "execution_id": ExecutionId::new_v7(),
            "verifier": {"kind": "Verifier", "name": "judge", "version": "1.0.0"},
            "subject": {"kind": "Agent", "name": "drafter", "version": "1.0.0"},
            "outcome": {"verdict": verdict, "requirements": []}
        }))
        .expect("result decodes");
        assert_eq!(
            [
                result.is_passed(),
                result.is_failed(),
                result.is_inconclusive()
            ],
            expected,
            "{verdict}"
        );
    }
}

/// Every input kind and route override round-trips, and malformed
/// declarations are refused.
///
/// # Panics
/// Panics when a request does not round-trip or a malformed one parses.
#[test]
fn verification_request_round_trips_every_input_kind() {
    let digest = "a".repeat(64);
    let uid = || CardUid::from_uuid(uuid::Uuid::now_v7()).expect("v7 uid");
    let request = json!({
        "verifier_card_uid": uid(),
        "card_uid": uid(),
        "inputs": {
            "answer": {"kind": "json", "value": {"text": "yes"}},
            "policy": {"kind": "file", "sha256": digest, "size_bytes": 10, "format": "pdf", "filename": "p.pdf"},
            "deck": {"kind": "artifact", "artifact": {"kind": "Artifact", "name": "decks", "version": "1.0.0"}, "path": "q3.pptx"},
            "trace": {"kind": "trace", "trace_id": "0af7651916cd43dd8448eb211c80319c"}
        },
        "execution_route_overrides": {"judge": {"kind": "wyrd_gateway", "deployment": "eu-west"}}
    });
    let parsed: VerificationRequest =
        serde_json::from_value(request.clone()).expect("documented request");
    assert_eq!(serde_json::to_value(&parsed).expect("serialize"), request);
    for invalid in [
        json!({"kind": "file", "sha256": "A".repeat(64), "size_bytes": 1, "format": "pdf"}),
        json!({"kind": "file", "sha256": digest, "size_bytes": 1, "format": "exe"}),
        json!({"kind": "json", "value": 1, "extra": true}),
    ] {
        assert!(
            serde_json::from_value::<InputDeclaration>(invalid.clone()).is_err(),
            "{invalid}"
        );
    }
}

/// Details with every locator kind, drift detail, provenance, step and
/// check tool calls with and without returned output for both
/// recipients, and a skipped step keep their documented wire form; a
/// historical record without a recipient reads as model-directed and a
/// historical requirement as calling no tools; records without a
/// returned size, naming a non-built-in tool or an unknown recipient, or
/// with a non-canonical digest are refused.
///
/// # Panics
/// Panics when the documented details do not round-trip.
#[test]
fn verification_result_round_trips_documented_outcome() {
    let result = json!({
        "execution_id": ExecutionId::new_v7(),
        "verifier": {"kind": "Verifier", "name": "msa-policy", "version": "1.0.0"},
        "subject": {"kind": "Agent", "name": "drafter", "version": "1.0.0"},
        "outcome": {
            "verdict": "failed",
            "requirements": [{
                "id": "liability-cap", "statement": "Cap at 12 months",
                "outcome": "failed", "reason": "cap is 24 months",
                "citations": [
                    {"slot": "contract", "locator": {"page": 7}},
                    {"slot": "deck", "locator": {"slide": 2}},
                    {"slot": "notes", "locator": {"lines": {"start": 1, "end": 3}}},
                    {"slot": "workbook", "locator": {"json_pointer": "/sheets/0/cells/1/value"}},
                    {"slot": "contract", "locator": {"region": {"page": 7, "x": 0.5, "y": 1.0, "width": 2.0, "height": 0.25}}}
                ],
                "check": {"kind": "assert", "path": "inputs.contract", "operator": "is_not_null"},
                "provenance": {"kind": "agent", "route": {"kind": "wyrd_gateway", "deployment": "eu-west"}},
                "tool_calls": [
                    {"tool": "code.run", "arguments": {"source": "1"}, "recipient": "model", "output_sha256": "d".repeat(64), "returned_bytes": 9},
                    {"tool": "fs.read", "arguments": {"path": "/inputs/a.txt"}, "recipient": "code", "output_sha256": "e".repeat(64), "returned_bytes": 40},
                    {"tool": "bifrost.query", "arguments": {"sql": "SELECT 1"}, "recipient": "code", "returned_bytes": 0, "error": "WYRD_PERMISSION_403_DENIED_RBAC: denied"}
                ]
            }, {
                "id": "stable", "statement": "Inputs are stable",
                "outcome": "not_applicable", "reason": "step skipped",
                "detail": {"drift": {"method": "Psi", "features": {}, "verdict": "NoDrift"}},
                "check": {"kind": "assert", "path": "inputs.contract", "operator": "is_not_null"},
                "step": "structure"
            }],
            "steps": [{
                "id": "structure", "status": "skipped", "attempts": 0, "duration_ms": 0,
                "reason": "when was false",
                "tool_calls": [
                    {"tool": "fs.read", "arguments": {"path": "/inputs/a.pdf"}, "recipient": "model", "output_sha256": "c".repeat(64), "returned_bytes": 512},
                    {"tool": "fs.search", "arguments": {"query": "cap"}, "recipient": "model", "returned_bytes": 0, "error": "workspace read timed out"}
                ]
            }],
            "evidence": {"contract": {"kind": "file", "sha256": "b".repeat(64), "size_bytes": 4, "format": "pdf"}}
        }
    });
    let parsed: VerificationDetails =
        serde_json::from_value(result.clone()).expect("documented details");
    assert_eq!(serde_json::to_value(&parsed).expect("serialize"), result);
    let recipients: Vec<ToolRecipient> = parsed.outcome.requirements[0]
        .tool_calls
        .iter()
        .map(|call| call.recipient)
        .collect();
    assert_eq!(
        recipients,
        [
            ToolRecipient::Model,
            ToolRecipient::Code,
            ToolRecipient::Code
        ],
        "new records keep their recipients"
    );
    assert!(
        parsed.outcome.requirements[1].tool_calls.is_empty(),
        "a requirement without calls carries none"
    );
    let typed = parsed
        .clone()
        .decode_data::<Map<String, Value>>()
        .expect("typed");
    assert_eq!(
        typed.outcome.requirements[0].tool_calls, parsed.outcome.requirements[0].tool_calls,
        "custom-data decoding keeps check tool calls"
    );
    let mut historical = result.clone();
    for call in historical["outcome"]["steps"][0]["tool_calls"]
        .as_array_mut()
        .expect("calls")
    {
        call.as_object_mut().expect("record").remove("recipient");
    }
    historical["outcome"]["requirements"][0]
        .as_object_mut()
        .expect("requirement")
        .remove("tool_calls");
    let historical: VerificationDetails =
        serde_json::from_value(historical).expect("historical details");
    assert!(
        historical.outcome.steps[0]
            .tool_calls
            .iter()
            .all(|call| call.recipient == ToolRecipient::Model),
        "a historical record without a recipient was model-directed"
    );
    assert!(
        historical.outcome.requirements[0].tool_calls.is_empty(),
        "a historical requirement has no tool calls"
    );
    assert_eq!(
        serde_json::to_value(&historical.outcome.steps[0].tool_calls[0]).expect("record")["recipient"],
        "model",
        "a newly emitted record names its recipient"
    );
    assert!(
        serde_json::from_value::<Verdict>(
            json!({"outcome": "passed", "reason": "ok", "citations": [], "score": 1})
        )
        .is_err()
    );
    for record in [
        json!({"tool": "fs.read", "arguments": {}}),
        json!({"tool": "http.fetch", "arguments": {}, "returned_bytes": 0}),
        json!({"tool": "fs.read", "arguments": {}, "output_sha256": "C".repeat(64), "returned_bytes": 1}),
        json!({"tool": "fs.read", "arguments": {}, "recipient": "python", "returned_bytes": 0}),
    ] {
        assert!(
            serde_json::from_value::<ToolCallRecord>(record.clone()).is_err(),
            "{record}"
        );
    }
}

/// Typed decoding converts every present requirement `data`, leaves
/// absent data absent, and refuses a mismatch with the requirement and
/// field path but never the payload, returning no partial result.
///
/// # Panics
/// Panics when a conversion succeeds or fails on the wrong side.
#[test]
fn typed_data_decodes_whole_results() {
    /// The caller's model of a scoring check's custom data, the type
    /// the typed read decodes each requirement's `data` into.
    #[derive(Debug, PartialEq, Deserialize)]
    struct Judge {
        /// The judge's score; a string here is the mismatch under test.
        score: f64,
    }
    let requirement = |id: &str, data: Value| {
        let mut requirement = json!({
            "id": id, "statement": "s", "outcome": "failed", "reason": "r",
            "check": {"kind": "assert", "path": "inputs.answer", "operator": "is_not_null"}
        });
        if !data.is_null() {
            requirement["data"] = data;
        }
        requirement
    };
    let result = |requirements: Vec<Value>| -> VerificationResult {
        serde_json::from_value(json!({
            "execution_id": ExecutionId::new_v7(),
            "verifier": {"kind": "Verifier", "name": "judge", "version": "1.0.0"},
            "subject": {"kind": "Agent", "name": "drafter", "version": "1.0.0"},
            "outcome": {"verdict": "failed", "requirements": requirements, "steps": [], "evidence": {}}
        }))
        .expect("result")
    };
    let typed = result(vec![
        requirement("scored", json!({"score": 0.25})),
        requirement("plain", Value::Null),
    ])
    .decode_data::<Judge>()
    .expect("typed");
    assert_eq!(
        typed.outcome.requirements[0].data,
        Some(Judge { score: 0.25 })
    );
    assert_eq!(typed.outcome.requirements[1].data, None);
    let error = result(vec![
        requirement("scored", json!({"score": 0.25})),
        requirement("secretive", json!({"score": "hunter2"})),
    ])
    .decode_data::<Judge>()
    .expect_err("mismatch");
    assert_eq!(error.code(), "WYRD_SDK_422_VERIFICATION_DATA_INVALID");
    assert_eq!(
        error.problem().details,
        json!({"requirement": "secretive", "path": ""})
    );
    assert!(!error.to_string().contains("hunter2"), "{error}");
    let error = result(vec![requirement(
        "keyed",
        json!({"outer": {"customer-secret@example.test": "wrong"}}),
    )])
    .decode_data::<std::collections::BTreeMap<String, std::collections::BTreeMap<String, u8>>>()
    .expect_err("mismatch under a returned key");
    let problem = serde_json::to_string(&error.problem()).expect("problem");
    assert!(!problem.contains("customer-secret"), "{problem}");
    assert!(!error.to_string().contains("customer-secret"), "{error}");
}

/// The full stored record of an execution judging every outcome kind:
/// failed custom data, drift detail, citations, an inline Agent check
/// whose named `response_format` only a compiler resolves, steps, and
/// evidence.
fn recorded(prompt: &Value) -> Value {
    json!({
        "execution_id": "0195a4b8-3c1d-7e00-8000-000000000001",
        "run_id": "run-1",
        "verifier": {"kind": "Verifier", "name": "judge", "version": "1.0.0"},
        "subject": {"kind": "Agent", "name": "drafter", "version": "1.0.0"},
        "deployment_environment": "prod",
        "outcome": {
            "verdict": "failed",
            "requirements": [{
                "id": "grounded", "statement": "Cites the policy", "outcome": "failed",
                "reason": "no citation", "actual": {"score": 0.25},
                "citations": [{"slot": "policy", "locator": {"page": 2}}],
                "data": {"score": 0.25},
                "check": {"kind": "agent", "agent": {
                    "prompt": prompt,
                    "execution_route": {"kind": "wyrd_gateway", "deployment": "judge"}
                }, "inputs": {"answer": "inputs.answer"}},
                "provenance": {"kind": "agent", "route": {"kind": "wyrd_gateway", "deployment": "judge"}}
            }, {
                "id": "present", "statement": "Has an answer", "outcome": "passed",
                "reason": "present",
                "check": {"kind": "assert", "path": "inputs.answer", "operator": "is_not_null"}
            }, {
                "id": "named", "statement": "Judged by the registered Agent",
                "outcome": "inconclusive", "reason": "provider refused",
                "check": {"kind": "agent", "agent": {"kind": "Agent", "name": "judge", "version": "1.0.0"}}
            }, {
                "id": "stable", "step": "structure", "statement": "Inputs are stable",
                "outcome": "not_applicable", "reason": "step skipped",
                "detail": {"drift": {"method": "Psi", "features": {}, "verdict": "NoDrift"}},
                "check": {"kind": "assert", "path": "inputs.answer", "operator": "is_not_null"}
            }],
            "steps": [{"id": "structure", "status": "skipped", "attempts": 0, "duration_ms": 0, "reason": "when was false"}],
            "evidence": {"answer": {"kind": "json", "value": {"text": "yes"}}}
        }
    })
}

/// The portable inline Prompt [`recorded`] judges with, declaring custom
/// data through the named `verdict` format.
fn portable_prompt() -> Value {
    json!({
        "provider": "openai", "model": "gpt-4o",
        "messages": [{"role": "user", "content": "{{answer}}"}],
        "response_format": {"kind": "verdict", "data": {
            "type": "object", "properties": {"score": {"type": "number"}},
            "required": ["score"], "additionalProperties": false
        }}
    })
}

/// The compact result keeps identity and every judgment field, custom
/// data and drift detail included, for each outcome kind, and omits the
/// check, provenance, steps, and evidence as absent keys rather than
/// nulls. Projecting stored details and decoding the stored record
/// directly agree; typed data decodes failed requirements and refuses a
/// mismatch without changing the decision. The published schema
/// declares no configuration field.
///
/// # Panics
/// Panics when a retained field is lost, an omitted field is present, or
/// the projections disagree.
#[test]
fn compact_results_preserve_judgments_without_configuration() {
    /// The caller's model of the judge's custom data.
    #[derive(Debug, PartialEq, Deserialize)]
    struct Judge {
        /// The judge's score.
        score: f64,
    }

    let record = recorded(&portable_prompt());
    let mut expected = record.clone();
    let outcome = expected["outcome"].as_object_mut().expect("outcome");
    outcome.remove("steps");
    outcome.remove("evidence");
    for requirement in outcome["requirements"]
        .as_array_mut()
        .expect("requirements")
    {
        let fields = requirement.as_object_mut().expect("requirement");
        fields.remove("check");
        fields.remove("provenance");
    }
    let projected = serde_json::from_value::<VerificationDetails>(record.clone())
        .expect("details")
        .compact();
    assert_eq!(
        serde_json::to_value(&projected).expect("serialize"),
        expected
    );
    let direct: VerificationResult =
        serde_json::from_value(record).expect("a compact read of the full record");
    assert_eq!(direct, projected, "both projections agree");
    let outcomes: Vec<_> = projected
        .outcome
        .requirements
        .iter()
        .map(|requirement| requirement.outcome)
        .collect();
    assert_eq!(
        outcomes,
        [
            RequirementOutcome::Failed,
            RequirementOutcome::Passed,
            RequirementOutcome::Inconclusive,
            RequirementOutcome::NotApplicable,
        ]
    );

    let typed = projected.clone().decode_data::<Judge>().expect("typed");
    assert_eq!(
        typed.outcome.requirements[0].data,
        Some(Judge { score: 0.25 })
    );
    assert_eq!(typed.outcome.verdict, projected.outcome.verdict);
    assert!(projected.decode_data::<BTreeMap<String, String>>().is_err());

    let schema =
        serde_json::to_value(crate::schema::schema_for::<VerificationResult>()).expect("schema");
    let definitions = &schema["$defs"];
    let names = |definition: &str| -> BTreeSet<String> {
        definitions[definition]["properties"]
            .as_object()
            .expect(definition)
            .keys()
            .cloned()
            .collect()
    };
    assert_eq!(
        names("VerificationOutcome"),
        BTreeSet::from(["verdict".to_owned(), "requirements".to_owned()])
    );
    assert!(names("RequirementResult").is_disjoint(&BTreeSet::from([
        "check".to_owned(),
        "provenance".to_owned()
    ])));
}

/// Details keep each inline Agent's authored Prompt, portable and
/// native, and a registered Agent reference exactly as recorded, and
/// agree with the compact result. Decoding never compiles: a Prompt
/// naming a format no compiler resolves still describes what was
/// recorded, while the executable form refuses it. Structural integrity
/// is still checked.
///
/// # Panics
/// Panics when the details change a recorded field, compile a Prompt, or
/// admit a malformed record.
#[test]
fn execution_details_preserve_authored_checks_without_compilation() {
    let native = json!({
        "provider": "anthropic", "model": "claude", "format": "messages",
        "body": {"max_tokens": 64, "messages": [{"role": "user", "content": [{"type": "text", "text": "{{answer}}"}]}]},
        "response_format": "verdict"
    });
    let unresolvable = {
        let mut prompt = portable_prompt();
        prompt["response_format"] = json!("not-a-format");
        prompt
    };
    for prompt in [portable_prompt(), native, unresolvable.clone()] {
        let record = recorded(&prompt);
        let details: VerificationDetails =
            serde_json::from_value(record.clone()).expect("details decode as recorded");
        assert_eq!(serde_json::to_value(&details).expect("serialize"), record);
        let Check::Agent(crate::card::verifier::AgentCheck { call, .. }) =
            &details.outcome.requirements[0].check
        else {
            panic!("an Agent check stays an Agent check");
        };
        assert_eq!(
            call.agent
                .as_inline()
                .map(|agent| agent.prompt.as_inline().is_some()),
            Some(true),
            "the inline Agent keeps its inline authored Prompt"
        );
        assert_eq!(
            details.outcome.requirements[2].check,
            serde_json::from_value(record["outcome"]["requirements"][2]["check"].clone())
                .expect("registered Agent reference")
        );
        let compact: VerificationResult = serde_json::from_value(record).expect("compact");
        assert_eq!(details.compact(), compact, "identity and judgments agree");
    }
    assert!(
        serde_json::from_value::<
            VerificationDetails<Map<String, Value>, crate::card::agent::Compiled>,
        >(recorded(&unresolvable))
        .is_err(),
        "the executable form compiles, and refuses the unresolvable format"
    );
    let mut malformed = recorded(&portable_prompt());
    malformed["outcome"]["requirements"][1]["check"]["extra"] = json!(true);
    assert!(serde_json::from_value::<VerificationDetails>(malformed).is_err());
}

/// Custom Verdict data obeys the inclusive size and depth bounds: exact
/// boundaries pass and one more byte or container fails, counting UTF-8
/// bytes, required JSON escapes, and wide arrays, with messages naming
/// the limit and never the data.
///
/// # Panics
/// Panics when a boundary value is judged on the wrong side.
#[test]
fn custom_verdict_data_obeys_limits() {
    let verdict = |data: Value| Verdict {
        outcome: VerificationVerdict::Passed,
        reason: "ok".to_owned(),
        citations: Vec::new(),
        data: Some(data.as_object().expect("object data").clone()),
    };
    let text = |unit: &str, count: usize, tail: &str| json!({"s": format!("{}{tail}", unit.repeat(count))});
    let wide = |last: u32| {
        let mut items = vec![json!(0); 32_763];
        items.push(json!(last));
        json!({"a": items})
    };
    let nested = |containers: usize| {
        let mut value = json!(1);
        for level in 1..containers {
            value = if level % 2 == 0 {
                json!({"o": value})
            } else {
                json!([value])
            };
        }
        json!({"r": value})
    };
    for (data, fits) in [
        (text("x", 65_528, ""), true),
        (text("x", 65_529, ""), false),
        (text("é", 32_764, ""), true),
        (text("é", 32_764, "x"), false),
        (text("\n", 32_764, ""), true),
        (text("\n", 32_764, "x"), false),
        (text("\u{1}", 10_921, "xx"), true),
        (text("\u{1}", 10_921, "xxx"), false),
        (wide(9), true),
        (wide(10), true),
        (wide(100), false),
        (nested(16), true),
        (nested(17), false),
    ] {
        let bytes = serde_json::to_vec(&data).expect("json").len();
        match verdict(data).check_data_bounds() {
            Ok(()) => assert!(fits, "{bytes} bytes must fail"),
            Err(message) => {
                assert!(!fits, "{bytes} bytes must pass: {message}");
                assert!(
                    message.contains("65536") || message.contains("16"),
                    "{message}"
                );
                assert!(
                    !message.contains("xxx") && !message.contains('é'),
                    "{message}"
                );
            }
        }
    }
    assert_eq!(
        serde_json::to_vec(&wide(10)).expect("json").len(),
        MAX_VERDICT_DATA_BYTES
    );
    let plain = Verdict {
        data: None,
        ..verdict(json!({}))
    };
    assert_eq!(plain.check_data_bounds(), Ok(()));
    assert!(
        serde_json::to_value(&plain)
            .expect("json")
            .get("data")
            .is_none(),
        "absent data is omitted"
    );
}

/// The plain Verdict schema is the portable structural target once
/// titles and descriptions are removed: an outcome enum, closed citation
/// objects, and five disjoint closed locator shapes under `anyOf`, with
/// no `oneOf`, `const`, numeric annotations, or `$ref` siblings. The
/// schema accepts every locator shape and refuses wrong outcomes,
/// missing or extra fields, and several locator keys, while values the
/// portable schema admits but `u32` cannot hold still fail decoding.
///
/// # Panics
/// Panics when the schema differs from the target or a value is judged
/// on the wrong side.
#[test]
fn plain_verdict_schema_is_portable() {
    /// Refuses a non-portable keyword or a `$ref` sibling anywhere.
    ///
    /// # Panics
    /// Panics at the first node holding `oneOf`, `const`, `minimum`,
    /// `format`, or a `$ref` with siblings.
    fn portable(value: &Value) {
        match value {
            Value::Object(map) => {
                assert!(!map.contains_key("$ref") || map.len() == 1, "{map:?}");
                for keyword in ["oneOf", "const", "minimum", "format"] {
                    assert!(!map.contains_key(keyword), "{keyword} in {map:?}");
                }
                map.values().for_each(portable);
            }
            Value::Array(items) => items.iter().for_each(portable),
            _ => {}
        }
    }
    /// The schema with every `title` and `description` removed.
    fn structure(value: &Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(key, _)| !matches!(key.as_str(), "title" | "description"))
                    .map(|(key, value)| (key.clone(), structure(value)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(structure).collect()),
            other => other.clone(),
        }
    }
    let schema = Value::Object(
        Verdict::response_format(&NamedResponseFormat::Name(VERDICT_FORMAT.to_owned()))
            .expect("resolves"),
    );
    let integer = || json!({"type": "integer"});
    let number = || json!({"type": "number"});
    let closed = |key: &str, value: Value| json!({"type": "object", "properties": {key: value}, "required": [key], "additionalProperties": false});
    let target = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "outcome": {"$ref": "#/$defs/VerificationVerdict"},
            "reason": {"type": "string"},
            "citations": {"type": "array", "items": {"$ref": "#/$defs/Citation"}}
        },
        "additionalProperties": false,
        "required": ["outcome", "reason", "citations"],
        "$defs": {
            "VerificationVerdict": {"type": "string", "enum": ["passed", "failed", "inconclusive"]},
            "Citation": {
                "type": "object",
                "properties": {
                    "slot": {"$ref": "#/$defs/SlotName"},
                    "locator": {"anyOf": [{"$ref": "#/$defs/Locator"}, {"type": "null"}]},
                    "quote": {"type": ["string", "null"]}
                },
                "additionalProperties": false,
                "required": ["slot", "locator", "quote"]
            },
            "SlotName": {"type": "string"},
            "Locator": {"anyOf": [
                closed("page", integer()),
                closed("slide", integer()),
                closed("lines", json!({
                    "type": "object",
                    "properties": {"start": integer(), "end": integer()},
                    "required": ["start", "end"],
                    "additionalProperties": false
                })),
                closed("json_pointer", json!({"type": "string"})),
                closed("region", json!({
                    "type": "object",
                    "properties": {
                        "page": integer(), "x": number(), "y": number(),
                        "width": number(), "height": number()
                    },
                    "required": ["page", "x", "y", "width", "height"],
                    "additionalProperties": false
                })),
            ]}
        }
    });
    assert_eq!(structure(&schema), target, "{schema:#}");
    portable(&schema);
    let validator = jsonschema::validator_for(&schema).expect("valid schema");
    let verdict = |outcome: Value, locator: Value| json!({"outcome": outcome, "reason": "r", "citations": [{"slot": "order", "locator": locator, "quote": null}]});
    for locator in [
        Value::Null,
        json!({"page": 1}),
        json!({"slide": 2}),
        json!({"lines": {"start": 1, "end": 3}}),
        json!({"json_pointer": "/a"}),
        json!({"region": {"page": 1, "x": 0.5, "y": 1, "width": 2, "height": 3}}),
    ] {
        let value = verdict(json!("failed"), locator);
        assert!(validator.is_valid(&value), "{value}");
        serde_json::from_value::<Verdict>(value.clone())
            .unwrap_or_else(|error| panic!("{value}: {error}"));
    }
    for value in [
        verdict(json!("FAIL"), json!({"page": 1})),
        verdict(json!("passed"), json!({"page": 1, "slide": 2})),
        verdict(json!("passed"), json!({"lines": {"start": 1}})),
        verdict(json!("passed"), json!({"page": 1, "extra": 1})),
        json!({"outcome": "passed", "reason": "r"}),
        json!({"outcome": "passed", "reason": "r", "citations": [], "extra": 1}),
        json!({"outcome": "passed", "reason": "r", "citations": [{"slot": "order"}]}),
        json!({"outcome": "passed", "reason": "r", "citations": [{"slot": "order", "locator": null}]}),
        json!({"outcome": "passed", "reason": "r", "citations": [{"slot": "order", "locator": null, "quote": 7}]}),
    ] {
        assert!(!validator.is_valid(&value), "{value}");
    }
    for page in [json!(-1), json!(4_294_967_296_u64)] {
        let value = verdict(json!("passed"), json!({"page": page}));
        assert!(validator.is_valid(&value), "{value}");
        assert!(
            serde_json::from_value::<Verdict>(value.clone()).is_err(),
            "{value}"
        );
    }
}

/// An expanded format embeds the authored `data` schema with only the
/// private `$id` added: its `oneOf`, `const`, numeric and `format`
/// keywords, optional fields, and local references keep their meaning
/// while the envelope around it is portable.
///
/// # Panics
/// Panics when an authored keyword changes or the data is not required.
#[test]
fn expanded_verdict_keeps_authored_data_schema() {
    let data = json!({
        "type": "object",
        "properties": {
            "score": {"type": "integer", "minimum": 1, "format": "int32", "description": "kept"},
            "kind": {"oneOf": [{"const": "a"}, {"const": "b"}]},
            "item": {"$ref": "#/$defs/item", "description": "kept"}
        },
        "required": ["score"],
        "$defs": {"item": {"type": "string", "minLength": 2}}
    });
    let format: NamedResponseFormat =
        serde_json::from_value(json!({"kind": "verdict", "data": data})).expect("format");
    let schema = Value::Object(Verdict::response_format(&format).expect("resolves"));
    let mut embedded = data.clone();
    embedded["$id"] = json!(DATA_RESOURCE);
    assert_eq!(schema["properties"]["data"], embedded);
    assert!(
        schema["required"]
            .as_array()
            .expect("required")
            .contains(&json!("data"))
    );
    assert!(schema["$defs"]["Locator"].get("anyOf").is_some());
    let validator = jsonschema::validator_for(&schema).expect("valid schema");
    let verdict =
        |data: Value| json!({"outcome": "passed", "reason": "r", "citations": [], "data": data});
    assert!(validator.is_valid(&verdict(json!({"score": 1, "kind": "a", "item": "ok"}))));
    for data in [
        json!({"score": 0}),
        json!({"score": 1, "kind": "c"}),
        json!({"score": 1, "item": "x"}),
        json!({}),
    ] {
        assert!(!validator.is_valid(&verdict(data.clone())), "{data}");
    }
}

/// Restriction admits exactly the reachable bare slots, and an empty set
/// leaves the schema unchanged.
///
/// # Panics
/// Panics when a slot outside the set, or a prefixed slot, is admitted.
#[test]
fn restrict_slots_admits_only_reachable_slots() {
    let plain = Value::Object(
        Verdict::response_format(&NamedResponseFormat::Name(VERDICT_FORMAT.to_owned()))
            .expect("resolves"),
    );
    let mut unchanged = plain.clone();
    Verdict::restrict_slots(&mut unchanged, &BTreeSet::new());
    assert_eq!(unchanged, plain);
    let mut schema = plain;
    let slots = ["order", "receipt"].map(|slot| SlotName::new(slot).expect(slot));
    Verdict::restrict_slots(&mut schema, &slots.into_iter().collect());
    let slot = jsonschema::validator_for(&schema["$defs"]["SlotName"]).expect("valid");
    assert!(slot.is_valid(&json!("order")) && slot.is_valid(&json!("receipt")));
    for wrong in ["inputs.order", "other", ""] {
        assert!(!slot.is_valid(&json!(wrong)), "{wrong}");
    }
}

/// A whole-source citation decodes from an omitted or `null` locator,
/// serializes without one, and a code check's omitted form is spelled as
/// the `null` the generated schema admits.
///
/// # Panics
/// Panics when either form fails to decode as the whole source or the
/// spelled response is refused.
#[test]
fn whole_source_citation_omits_its_locator() {
    let whole = Citation {
        slot: SlotName::new("answer").expect("slot"),
        locator: None,
        quote: None,
    };
    for form in [
        json!({"slot": "answer"}),
        json!({"slot": "answer", "locator": null}),
        json!({"slot": "answer", "locator": null, "quote": null}),
    ] {
        assert_eq!(
            serde_json::from_value::<Citation>(form).expect("decodes"),
            whole
        );
    }
    assert_eq!(
        serde_json::to_value(&whole).expect("encodes"),
        json!({"slot": "answer"})
    );
    let schema = Value::Object(
        Verdict::response_format(&NamedResponseFormat::Name(VERDICT_FORMAT.to_owned()))
            .expect("resolves"),
    );
    let validator = jsonschema::validator_for(&schema).expect("valid schema");
    let mut response =
        json!({"outcome": "passed", "reason": "r", "citations": [{"slot": "answer"}, 3]});
    assert!(!validator.is_valid(&response));
    Verdict::spell_whole_source(&mut response);
    assert_eq!(
        response["citations"][0],
        json!({"slot": "answer", "locator": null, "quote": null})
    );
    assert_eq!(
        response["citations"][1],
        json!(3),
        "a non-citation is left to validation"
    );
    response["citations"].as_array_mut().expect("list").pop();
    assert!(validator.is_valid(&response), "{response}");
}

/// A reference-citing schema admits only `{reference}` citations and
/// keeps the rest of the Verdict, custom data included, unchanged.
///
/// # Panics
/// Panics when a reference is refused, a slot-and-locator citation is
/// admitted, or the data member changes.
#[test]
fn a_reference_schema_cites_only_issued_references() {
    let format = serde_json::from_value::<NamedResponseFormat>(json!({
        "kind": "verdict",
        "data": {"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]}
    }))
    .expect("format");
    let declared = Value::Object(Verdict::response_format(&format).expect("resolves"));
    let mut schema = declared.clone();
    Verdict::cite_by_reference(&mut schema, &BTreeSet::new());
    assert_eq!(schema["properties"]["data"], declared["properties"]["data"]);
    let validator = jsonschema::validator_for(&schema).expect("valid schema");
    let answer = |citation: Value| json!({"outcome": "passed", "reason": "r", "citations": [citation], "data": {"n": 1}});
    for cited in [
        json!({"reference": "ref-a-1", "quote": null}),
        json!({"reference": "ref-a-1", "quote": "one sentence"}),
    ] {
        assert!(validator.is_valid(&answer(cited.clone())), "{cited}");
    }
    for wrong in [
        json!({"reference": "ref-a-1"}),
        json!({"slot": "answer", "locator": null, "quote": null}),
        json!({"reference": "ref-a-1", "slot": "answer"}),
        json!({"reference": 1}),
    ] {
        assert!(!validator.is_valid(&answer(wrong.clone())), "{wrong}");
    }
}

/// A highlight is the quoted text on a citation: it round-trips, and
/// a citation without one serializes as before.
///
/// # Panics
/// Panics when the quote is lost or an absent one is written.
#[test]
fn a_citation_carries_its_quoted_highlight() {
    let wire =
        json!({"slot": "book", "locator": {"json_pointer": "/text"}, "quote": "one sentence"});
    let cited: Citation = serde_json::from_value(wire.clone()).expect("decodes");
    assert_eq!(cited.quote.as_deref(), Some("one sentence"));
    assert_eq!(serde_json::to_value(&cited).expect("encodes"), wire);
}

/// A reference-citing schema given the check's prompt sources also
/// admits a direct citation of one of them, with an optional quote, and
/// still refuses a slot the prompt does not carry.
///
/// # Panics
/// Panics when a prompt source cannot be cited directly, a reference is
/// refused, or another slot is admitted.
#[test]
fn a_reference_schema_also_cites_the_prompt_sources() {
    let mut schema = Value::Object(
        Verdict::response_format(&NamedResponseFormat::Name(VERDICT_FORMAT.to_owned()))
            .expect("resolves"),
    );
    let prompt = BTreeSet::from([SlotName::new("report").expect("slot")]);
    Verdict::cite_by_reference(&mut schema, &prompt);
    let validator = jsonschema::validator_for(&schema).expect("valid schema");
    let answer =
        |citation: Value| json!({"outcome": "passed", "reason": "r", "citations": [citation]});
    for cited in [
        json!({"reference": "ref-a-1", "quote": null}),
        json!({"slot": "report", "locator": {"json_pointer": "/text"}, "quote": null}),
        json!({"slot": "report", "locator": null, "quote": "one sentence"}),
    ] {
        assert!(validator.is_valid(&answer(cited.clone())), "{cited}");
    }
    for wrong in [
        json!({"slot": "policy", "locator": null, "quote": null}),
        json!({"slot": "report", "reference": "ref-a-1", "locator": null, "quote": null}),
    ] {
        assert!(!validator.is_valid(&answer(wrong.clone())), "{wrong}");
    }
}

/// A result recorded before rejected citations existed still reads: its
/// precise citation is kept, it has no rejections, and it is written back
/// unchanged rather than claiming its citations were checked again.
///
/// # Panics
/// Panics when the historical result fails to decode or round-trip.
#[test]
fn a_historical_result_reads_without_rejections() {
    let recorded = json!({
        "id": "grounded",
        "statement": "The answer is grounded",
        "outcome": "passed",
        "reason": "cited",
        "citations": [{"slot": "answer", "locator": {"lines": {"start": 1, "end": 2}}}],
    });
    let result: RequirementResult = serde_json::from_value(recorded.clone()).expect("decodes");
    assert_eq!(result.citations.len(), 1);
    assert!(result.rejected_citations.is_empty());
    assert_eq!(serde_json::to_value(&result).expect("encodes"), recorded);
}

/// A delayed idempotency conflict is reported with the existing stable
/// code on the execution status.
///
/// # Panics
/// Panics when the code or message is not carried over.
#[test]
fn verification_error_carries_idempotency_conflict() {
    let error = VerificationError::from(&WyrdError::RegistryIdempotencyConflict {
        message: "key reused with different content".to_owned(),
        details: json!({}),
    });
    assert_eq!(error.code, "WYRD_REGISTRY_409_IDEMPOTENCY_CONFLICT");
    assert_eq!(error.message, "key reused with different content");
}
