//! Verdict citations: precision, references and in-conversation repair.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use skald_spec::{NamedResponseFormat, ProviderRequest, ProviderResponse};
use skald_tool::{AgentTool, ToolError, ToolRegistry};
use tokio::time::Instant;
use vala_verify_agent::{AgentExecutor, AgentToolset, EvidenceMedia, ToolSession};
use vala_verify_eval::{
    BlockCall, BlockError, CallInput, CallValue, CheckExecutor, CheckOutput, EngineError,
    EvidenceReader, EvidenceReferences, Position, Retained, ToolCallsOwner,
};
use wyrd_spec::card::agent::BuiltinTool;
use wyrd_spec::card::verifier::{AgentCall, Check};
use wyrd_spec::ids::SlotName;
use wyrd_spec::reference::InlineableRef;
use wyrd_spec::verification::execution::{
    Citation, ExecutedOutcome, InputDeclaration, Locator, Producer, RequirementOutcome, Verdict,
};
use wyrd_spec::verification::{TaskId, VerificationVerdict};

use crate::support::{
    FixedToolset, NativeMedia, PinnedDeck, Recording, bound, from_deck, input, iterations, limits,
    named_judge, once, openai_text_response, read_call, recording, run_document, sourced, tid,
};

/// An `fs.read` double returning fixed text with one pre-issued evidence
/// reference.
struct ReferencedRead(String);

#[async_trait]
impl AgentTool for ReferencedRead {
    /// The built-in wire name.
    fn name(&self) -> &str {
        BuiltinTool::FsRead.as_str()
    }

    /// A fixed description.
    fn description(&self) -> &'static str {
        "read a workspace file"
    }

    /// Any object.
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Any object.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Return the fixed passage and its reference.
    ///
    /// # Errors
    /// Never fails.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Ok(json!({"text": "revenue is 42", "reference": self.0}))
    }
}

/// A toolset binding [`ReferencedRead`] whose session resolves against
/// `references`.
struct ReferencedToolset {
    /// The attempt's references, holding the one the read returns.
    references: EvidenceReferences,
    /// The reference the read returns.
    id: String,
}

#[async_trait]
impl AgentToolset for ReferencedToolset {
    /// Open a session holding only [`ReferencedRead`].
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses its one tool.
    async fn open(
        &self,
        _id: &TaskId,
        _workspace: &BTreeMap<String, CallInput>,
        _deadline: Instant,
        _tools: &[BuiltinTool],
        _sources: &[wyrd_spec::card::agent::McpSelection],
        _producer: Option<&Producer>,
    ) -> Result<ToolSession, BlockError> {
        let registry = ToolRegistry::new();
        registry
            .register(Arc::new(ReferencedRead(self.id.clone())))
            .expect("one tool registers");
        Ok(ToolSession::new(registry, limits(), Box::new(()))
            .with_references(self.references.clone()))
    }
}

/// Run `call` as a check over a `/inputs/report.txt` workspace drawn from
/// the `deck` slot.
///
/// # Errors
/// Returns the executor's [`BlockError`] for the check.
async fn workspace_check(
    executor: &AgentExecutor,
    call: &AgentCall,
    inputs: BTreeMap<String, CallInput>,
) -> Result<CheckOutput, BlockError> {
    execute_workspace(executor, &Check::Agent(call.clone().into()), inputs, 1).await
}

/// Run a declared check with the deck workspace and the supplied attempt number.
///
/// # Errors
/// Returns the executor's failure unchanged.
///
/// # Panics
/// Panics when the fixed slot name is invalid.
async fn execute_workspace(
    executor: &AgentExecutor,
    block: &Check,
    inputs: BTreeMap<String, CallInput>,
    attempt: u32,
) -> Result<CheckOutput, BlockError> {
    let id = tid("grounded");
    let calls = ToolCallsOwner::default();
    let output = CheckExecutor::execute(
        executor,
        BlockCall {
            id: &id,
            position: Position::VerifierCheck,
            block,
            inputs,
            workspace: BTreeMap::from([(
                "/inputs/report.txt".to_owned(),
                CallInput {
                    value: CallValue::Json(json!("report").into()),
                    sources: BTreeSet::from([SlotName::new("deck").expect("slot")]),
                },
            )]),
            deadline: Instant::now() + Duration::from_secs(30),
            attempt,
            item_index: None,
            iteration_index: None,
            tool_calls: calls.handle(),
        },
    )
    .await;
    calls.settle().await;
    output
}

/// `call` given `fs.read` and the `deck` slot mounted as its workspace.
///
/// # Panics
/// Panics when the fixed mount does not decode.
fn reading(mut call: AgentCall) -> AgentCall {
    if let InlineableRef::Inline(spec) = &mut call.agent {
        spec.tool_names = vec!["fs.read".to_owned()];
    }
    call.workspace = BTreeMap::from([(
        "/inputs/report.txt".to_owned(),
        serde_json::from_value(json!("inputs.deck")).expect("the mount decodes"),
    )]);
    call
}

/// The text of the last user turn `request` sends.
fn last_user_turn(request: &ProviderRequest) -> String {
    let body = serde_json::to_value(request).expect("request serializes");
    body["body"]["messages"]
        .as_array()
        .and_then(|messages| {
            messages
                .iter()
                .rev()
                .find(|message| message["role"] == "user")
        })
        .map(|message| message["content"].to_string())
        .unwrap_or_default()
}

/// Decode the policy through the same wire form as a registered Agent check.
///
/// # Panics
/// Panics if the policy or the inline judge fails to round-trip.
fn required_judge(call: &AgentCall, precision: &str) -> Check {
    let mut check = json!(Check::Agent(call.clone().into()));
    check["citations_required"] = json!(true);
    if precision != "source" {
        check["citation_precision"] = json!(precision);
    }
    serde_json::from_value(check).expect("a required Agent check accepts this precision")
}

/// One complete provider answer, with a distinct reason to identify the turn.
fn cited_answer(reason: &str, citations: Value) -> ProviderResponse {
    openai_text_response(
        &json!({"outcome": "passed", "reason": reason, "citations": citations}).to_string(),
    )
}

/// Reuse one prepared Prompt across precision changes. A direct citation
/// supplies its own quote even with tool references enabled.
///
/// # Panics
/// Panics if the stored Prompt changes, guidance crosses calls, or a
/// direct citation needs a repair despite an exact passage.
#[tokio::test(flavor = "multi_thread")]
async fn precision_guidance_is_invocation_local() {
    let call = reading(named_judge(json!("verdict")));
    let sequence = ["source", "passage", "location", "passage", "source"];
    let citation = json!({"slot": "deck", "locator": {"page": 3}, "quote": "revenue is 42"});
    let (executor, provider) = recording(
        sequence
            .iter()
            .map(|_| cited_answer("direct", json!([citation])))
            .collect(),
    );
    let executor = executor.with_toolset(Arc::new(FixedToolset));
    for (at, precision) in sequence.into_iter().enumerate() {
        let check = required_judge(&call, precision);
        let stored = json!(check);
        let output = execute_workspace(&executor, &check, from_deck(json!("revenue is 42")), 1)
            .await
            .expect("the direct passage validates");
        assert_eq!(json!(output.verdict.citations), json!([citation]));
        assert_eq!(json!(check), stored);
        let requests = provider.requests.lock().expect("unpoisoned");
        assert_eq!(requests.len(), at + 1);
        let schema = &json!(requests[at])["body"]["response_format"]["json_schema"]["schema"];
        let reference = schema["$defs"]["Citation"]["anyOf"]
            .as_array()
            .expect("citation alternatives")
            .iter()
            .find(|variant| variant["properties"].get("reference").is_some())
            .expect("reference citation");
        for (members, expected) in [
            (
                &reference["properties"]["quote"]["type"],
                ["string", "null"],
            ),
            (&reference["required"], ["reference", "quote"]),
        ] {
            let members = members.as_array().expect("schema members");
            assert_eq!(members.len(), expected.len(), "{members:?}");
            for name in expected {
                assert!(
                    members.iter().any(|item| item == name),
                    "missing {name} in {members:?}"
                );
            }
        }
        let guidance = [
            &schema["properties"]["citations"]["description"],
            &schema["$defs"]["Citation"]["description"],
            &reference["description"],
            &reference["properties"]["quote"]["description"],
        ]
        .into_iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
        let selects = guidance.contains("null")
            && ["shown", "displayed", "returned"]
                .iter()
                .any(|word| guidance.contains(word));
        assert_eq!(selects, precision == "passage", "{precision}: {guidance}");
        if selects {
            assert!(
                ["substring", "narrow", "part of", "portion"]
                    .iter()
                    .any(|word| guidance.contains(word)),
                "{guidance}"
            );
        }
    }
}

/// Issue a page reference in a separate attempt's registry.
///
/// # Panics
/// Panics if the page cannot be issued.
fn deck_read() -> ReferencedToolset {
    let references = EvidenceReferences::new();
    let mut id = String::new();
    assert!(references.issue_with(
        &Citation {
            slot: SlotName::new("deck").expect("slot"),
            locator: Some(Locator::Page(3)),
            quote: None,
        },
        |issued| {
            issued.clone_into(&mut id);
            true
        }
    ));
    ReferencedToolset { references, id }
}

/// A previous attempt's delivered ID and a second live registry's ID
/// remain invalid on retry. Only the current session resolves its own ID.
///
/// # Panics
/// Panics on cross-attempt resolution, leaked evidence, or extra turns.
#[tokio::test(flavor = "multi_thread")]
async fn precision_reference_scope_survives_repair_and_exhaustion() {
    let call = iterations(reading(named_judge(json!("verdict"))), 3);
    let old = deck_read();
    let stale = old.id.clone();
    let valid = |id: &str| json!([{"reference": id, "quote": null}]);
    let (executor, _) = recording(vec![read_call(), cited_answer("first", valid(&stale))]);
    let first = execute_workspace(
        &executor.with_toolset(Arc::new(old)),
        &required_judge(&call, "source"),
        from_deck(json!("report")),
        1,
    )
    .await
    .expect("the initial attempt resolves its own reference");
    assert_eq!(first.verdict.citations[0].locator, Some(Locator::Page(3)));

    let foreign = deck_read();
    for precision in ["source", "passage"] {
        for exhaust in [false, true] {
            let current = deck_read();
            let bad = json!([
                {"slot": "deck", "locator": {"page": 3}, "quote": "revenue is 42"},
                {"reference": stale, "quote": "secret-quote"},
                {"reference": foreign.id, "quote": null},
                {"reference": "ref-never-issued", "quote": null},
            ]);
            let fixed = if exhaust {
                bad.clone()
            } else if precision == "source" {
                valid(&current.id)
            } else {
                json!([bad[0]])
            };
            let (executor, provider) = recording(vec![
                read_call(),
                cited_answer("invalid", bad),
                cited_answer("last", fixed),
            ]);
            let id = current.id.clone();
            let result = execute_workspace(
                &executor.with_toolset(Arc::new(current)),
                &required_judge(&call, precision),
                from_deck(json!("revenue is 42")),
                2,
            )
            .await;
            let requests = provider.requests.lock().expect("unpoisoned");
            assert_eq!(requests.len(), 3);
            let correction = last_user_turn(&requests[2]);
            assert!(!correction.contains("citations[0]"), "{correction}");
            for at in 1..=3 {
                assert!(
                    correction.contains(&format!("citations[{at}]: ")),
                    "{correction}"
                );
            }
            for secret in [
                &stale[..],
                &foreign.id,
                &id,
                "secret-quote",
                "revenue is 42",
                "ref-never-issued",
            ] {
                assert!(!correction.contains(secret), "{correction}");
            }
            if exhaust {
                let Err(BlockError::Terminal { reason }) = result else {
                    panic!("expected invalid output, got {result:?}")
                };
                assert!(
                    reason.contains("reference")
                        && !reason.contains(&stale)
                        && !reason.contains(&foreign.id),
                    "{reason}"
                );
            } else {
                let output = result.expect("corrected judgment");
                assert_eq!(output.verdict.reason, "last");
                assert_eq!(output.verdict.citations.len(), 1);
                let citation = &output.verdict.citations[0];
                assert_eq!(citation.slot.as_str(), "deck");
                assert_eq!(citation.locator, Some(Locator::Page(3)));
                assert_eq!(
                    citation.quote.as_deref(),
                    (precision == "passage").then_some("revenue is 42")
                );
            }
        }
    }
}

/// A reachable document whose original is available unless the first
/// validation attempt encounters process pressure or a storage outage.
#[derive(Default)]
struct ReviewEvidence {
    /// The first access failure, consumed exactly once.
    fault: std::sync::Mutex<Option<BlockError>>,
}

#[async_trait]
impl EvidenceMedia for ReviewEvidence {
    /// These checks use only text.
    ///
    /// # Errors
    /// Rejects any unexpected media request.
    async fn media(&self, evidence: &InputDeclaration) -> NativeMedia {
        PinnedDeck.media(evidence).await
    }
}

#[async_trait]
impl EvidenceReader for ReviewEvidence {
    /// Allow the document root and the exact report field. A bad quote
    /// must still fail after a model exhausts the correction budget.
    ///
    /// # Errors
    /// Returns the configured first validation failure.
    ///
    /// # Panics
    /// Panics on a poisoned probe or if a pull request reaches this reader.
    async fn validate(&self, citations: &[&Citation]) -> Result<Vec<Option<String>>, BlockError> {
        if let Some(error) = self.fault.lock().expect("unpoisoned").take() {
            return Err(error);
        }
        Ok(citations
            .iter()
            .map(|c| {
                assert_eq!(c.slot.as_str(), "document");
                let valid = match &c.locator {
                    None => c.quote.is_none(),
                    Some(Locator::JsonPointer(pointer)) if pointer.is_empty() => c.quote.is_none(),
                    Some(Locator::JsonPointer(pointer)) if pointer == "/text" => {
                        c.quote.is_none() || c.quote.as_deref() == Some("report")
                    }
                    _ => false,
                };
                (!valid).then(|| "the original does not contain the selected text".to_owned())
            })
            .collect())
    }
}

/// Run the Agent loop and its final classification with the same reader.
///
/// # Errors
/// Propagates engine failures including capacity refusal.
///
/// # Panics
/// Panics on an invalid fixture.
async fn reviewed_document(
    precision: &str,
    responses: Vec<ProviderResponse>,
    evidence: Arc<ReviewEvidence>,
) -> (Result<Retained<ExecutedOutcome>, EngineError>, Recording) {
    let call = iterations(reading(named_judge(json!("verdict"))), 2);
    let check = bound(required_judge(&call, precision));
    let (executor, provider) = recording(responses);
    let spec = json!({
        "inputs": {"document": {"type": "json"}},
        "requirements": [{"id": "grounded", "statement": "Grounded", "check": check}]
    });
    let result = run_document(
        executor
            .with_toolset(Arc::new(FixedToolset))
            .with_evidence(evidence.clone()),
        spec,
        json!({"text":"report"}),
        Some(evidence),
    )
    .await;
    (result, provider)
}

/// A genuine original, its root, a location and its highlight cross the
/// same review and settlement sites. A final rejected citation keeps its
/// diagnostic and cannot become an accepted judgment.
///
/// # Panics
/// Panics on a spurious or missing correction, or lost final diagnostics.
#[tokio::test(flavor = "multi_thread")]
async fn precision_direct_citations_repair_and_settle() {
    let cited =
        |locator: Value, quote: Value| json!({"slot":"document","locator":locator,"quote":quote});
    let location = json!({"json_pointer":"/text"});
    let exact = cited(location.clone(), json!("report"));
    let cases = [
        (cited(Value::Null, Value::Null), 0),
        (cited(json!({"json_pointer":""}), Value::Null), 0),
        (cited(location.clone(), Value::Null), 1),
        (exact.clone(), 2),
        (cited(location, json!("private-alteration")), -1),
    ];
    for (level, precision) in [(0, "source"), (1, "location"), (2, "passage")] {
        for (initial, supported) in &cases {
            let repair = *supported < level;
            for exhaust in [false, true].into_iter().take(if repair { 2 } else { 1 }) {
                let final_citation = if repair && !exhaust { &exact } else { initial };
                let (result, provider) = reviewed_document(
                    precision,
                    vec![
                        cited_answer("first", json!([initial])),
                        cited_answer("last", json!([final_citation])),
                    ],
                    Arc::default(),
                )
                .await;
                let result = result.expect("engine settles");
                let judged = &result.requirements[0].result;
                let requests = provider.requests.lock().expect("unpoisoned");
                assert_eq!(
                    requests.len(),
                    if repair { 2 } else { 1 },
                    "{precision}: {initial} {judged:?}"
                );
                if repair {
                    let correction = last_user_turn(&requests[1]);
                    assert!(
                        correction.contains("citations[0]: ")
                            && !correction.contains("private-alteration")
                            && !correction.contains("report"),
                        "{correction}"
                    );
                }
                let expected: Citation =
                    serde_json::from_value(final_citation.clone()).expect("citation");
                if exhaust {
                    assert_eq!(judged.outcome, RequirementOutcome::Inconclusive);
                    assert!(
                        judged.citations.is_empty()
                            && judged.data.is_none()
                            && judged.detail.is_none()
                    );
                    assert_eq!(judged.rejected_citations.len(), 1);
                    assert_eq!(judged.rejected_citations[0].citation, expected);
                    assert!(!judged.rejected_citations[0].reason.is_empty());
                } else {
                    assert_eq!(judged.outcome, RequirementOutcome::Passed);
                    assert_eq!(judged.reason, if repair { "last" } else { "first" });
                    assert_eq!(judged.citations, [expected]);
                    assert!(judged.rejected_citations.is_empty());
                }
            }
        }
    }
}

/// A first-read outage cannot disappear behind a successful second read,
/// turn into model feedback or gain a judgment.
///
/// # Panics
/// Panics if the engine swallows or reclassifies a validation error.
#[tokio::test(flavor = "multi_thread")]
async fn precision_review_keeps_operational_failures() {
    for error in [
        BlockError::Busy {
            reason: "capacity".into(),
        },
        BlockError::Retryable {
            reason: "storage".into(),
        },
    ] {
        let busy = matches!(error, BlockError::Busy { .. });
        let evidence = Arc::new(ReviewEvidence {
            fault: std::sync::Mutex::new(Some(error)),
        });
        let (result, provider) = reviewed_document(
            "passage",
            vec![cited_answer(
                "first",
                json!([{
                    "slot":"document","locator":{"json_pointer":"/text"},"quote":"report"
                }]),
            )],
            evidence.clone(),
        )
        .await;
        assert!(evidence.fault.lock().expect("unpoisoned").is_none());
        assert_eq!(provider.requests.lock().expect("unpoisoned").len(), 1);
        if busy {
            assert!(matches!(result, Err(EngineError::Busy(reason)) if reason == "capacity"));
        } else {
            let result = result.expect("check failure settles");
            let judged = &result.requirements[0].result;
            assert_eq!(judged.outcome, RequirementOutcome::Inconclusive);
            assert_eq!(judged.reason, "storage");
            assert!(
                judged.citations.is_empty()
                    && judged.rejected_citations.is_empty()
                    && judged.detail.is_none()
            );
        }
    }
}

/// Pull request quotes must wait for the engine's retained extraction,
/// including a quote that will not match it.
///
/// # Panics
/// Panics if review reads the document store or requests a correction.
#[tokio::test(flavor = "multi_thread")]
async fn precision_pull_request_waits_for_settlement() {
    let call = reading(named_judge(json!("verdict")));
    for quote in ["report", "mismatch"] {
        let citation =
            json!({"slot":"pull_request","locator":{"json_pointer":"/title"},"quote":quote});
        let (executor, provider) = recording(vec![cited_answer("first", json!([citation]))]);
        let executor = executor
            .with_toolset(Arc::new(FixedToolset))
            .with_evidence(Arc::new(ReviewEvidence::default()));
        let output = execute_workspace(
            &executor,
            &required_judge(&call, "passage"),
            sourced("report", &["pull_request"]),
            1,
        )
        .await
        .expect("defer judgment");
        assert_eq!(provider.requests.lock().expect("unpoisoned").len(), 1);
        assert_eq!(json!(output.verdict.citations), json!([citation]));
    }
}

/// Waiving citations for an inconclusive answer still requires the
/// declared data shape and never accepts a top-level server detail.
///
/// # Panics
/// Panics on a leaked answer, rejected valid neighbor or accepted spoof.
#[tokio::test(flavor = "multi_thread")]
async fn precision_abstention_respects_the_stored_format() {
    let format = json!({"kind": "verdict", "data": {
        "type":"object", "properties":{"score":{"type":"number"}},
        "required":["score"], "additionalProperties":false
    }});
    let call = once(reading(named_judge(format)));
    let mut wire = json!(Check::Agent(call.into()));
    wire["citations_required"] = json!(true);
    wire["allow_uncited_inconclusive"] = json!(true);
    wire["citation_precision"] = json!("passage");
    let check = serde_json::from_value::<Check>(wire).expect("passage and abstention");
    let valid = json!({"outcome":"inconclusive","reason":"missing context","citations":[],"data":{"score":0.5}});
    let mut malformed = valid.clone();
    malformed["data"]["score"] = json!("private-error");
    let mut spoof = valid.clone();
    spoof["detail"] = json!({"kind":"abstention","note":"private-error"});
    for (answer, accepted) in [(&valid, true), (&malformed, false), (&spoof, false)] {
        let (executor, provider) = recording(vec![openai_text_response(&answer.to_string())]);
        let result = execute_workspace(
            &executor.with_toolset(Arc::new(FixedToolset)),
            &check,
            from_deck(json!("report")),
            1,
        )
        .await;
        assert_eq!(provider.requests.lock().expect("unpoisoned").len(), 1);
        if accepted {
            let output = result.expect("schema-valid authored inconclusive");
            assert_eq!(output.verdict.outcome, VerificationVerdict::Inconclusive);
            assert_eq!(json!(output.verdict.data), valid["data"]);
            assert_eq!(output.verdict.reason, "missing context");
        } else {
            assert!(
                matches!(result, Err(BlockError::Terminal { reason }) if !reason.contains("private-error"))
            );
        }
    }
}

/// A workspace judge may cite a tool-read passage by reference and its own
/// prompt input directly in one answer. Citations that do not hold, here an
/// invented reference and twenty-one pages the deck lacks, are sent back
/// once, in one correction naming every one by index and reason without
/// echoing it, and the corrected answer is the Verdict recorded.
///
/// # Panics
/// Panics when the invalid answer ends the check, the correction is split
/// or echoes the invented reference, or the corrected citations differ.
#[tokio::test(flavor = "multi_thread")]
async fn check_agent_corrects_invalid_citations_in_one_message() {
    let references = EvidenceReferences::new();
    let page = |number| Citation {
        slot: SlotName::new("deck").expect("slot"),
        locator: Some(Locator::Page(number)),
        quote: None,
    };
    let mut id = String::new();
    references.issue_with(&page(3), |issued| {
        issued.clone_into(&mut id);
        true
    });
    let toolset = Arc::new(ReferencedToolset {
        references,
        id: id.clone(),
    });
    let answer = |citations: Value| {
        openai_text_response(
            &json!({"outcome": "passed", "reason": "read", "citations": citations}).to_string(),
        )
    };
    let mut invalid = vec![json!({"reference": "ref-invented-9", "quote": null})];
    invalid.extend(
        (9..30).map(|absent| json!({"slot": "deck", "locator": {"page": absent}, "quote": null})),
    );
    invalid.push(json!({"slot": "deck", "locator": {"page": 1}, "quote": null}));
    let (executor, provider) = recording(vec![
        read_call(),
        answer(Value::Array(invalid)),
        answer(json!([
            {"reference": id, "quote": null},
            {"slot": "deck", "locator": {"page": 2}, "quote": null},
        ])),
    ]);
    let executor = executor
        .with_toolset(toolset)
        .with_evidence(Arc::new(PinnedDeck));

    let output = workspace_check(
        &executor,
        &reading(named_judge(json!("verdict"))),
        from_deck(json!("ok")),
    )
    .await
    .expect("the corrected answer is the Verdict");

    assert_eq!(output.verdict.citations, vec![page(3), page(2)]);
    let requests = provider.requests.lock().expect("unpoisoned").clone();
    assert_eq!(requests.len(), 3, "one correction turn");
    let correction = last_user_turn(&requests[2]);
    assert!(
        correction.contains("- citations[0]: the reference was not returned"),
        "{correction}"
    );
    for absent in 1..=21 {
        let listed = format!("- citations[{absent}]: slot deck has no such location");
        assert!(correction.contains(&listed), "{absent}: {correction}");
    }
    assert!(!correction.contains("citations[22]"), "{correction}");
    assert!(!correction.contains("more citations"), "{correction}");
    assert!(!correction.contains("ref-invented-9"), "{correction}");
}

/// Only the named `verdict` format cites by reference. A raw schema equal
/// to the canonical Verdict, `$defs/Citation` included, keeps its slot and
/// locator citation item in the provider request, and its canonical answer
/// passes as authored. The named format with the same workspace and
/// `fs.read` sends a reference-only item, and the reference its tool
/// returned resolves to the canonical citation recorded.
///
/// # Panics
/// Panics when the raw schema is rewritten, its canonical answer refused,
/// or the named reference does not resolve.
#[tokio::test(flavor = "multi_thread")]
async fn check_agent_cites_by_reference_only_for_the_named_verdict_format() {
    let references = EvidenceReferences::new();
    let page = Citation {
        slot: SlotName::new("deck").expect("slot"),
        locator: Some(Locator::Page(3)),
        quote: None,
    };
    let mut id = String::new();
    references.issue_with(&page, |issued| {
        issued.clone_into(&mut id);
        true
    });
    let toolset = Arc::new(ReferencedToolset {
        references,
        id: id.clone(),
    });
    let sent_citation = |request: &ProviderRequest| {
        let body = serde_json::to_value(request).expect("request serializes");
        body["body"]["response_format"]["json_schema"]["schema"]["$defs"]["Citation"].clone()
    };
    let canonical = Verdict::response_format(&NamedResponseFormat::Name("verdict".to_owned()))
        .expect("the named format resolves");
    let raw = reading(named_judge(Value::Object(canonical.clone())));
    let named = reading(named_judge(json!("verdict")));

    let (executor, provider) = recording(vec![
        read_call(),
        openai_text_response(
            &json!({"outcome": "passed", "reason": "read", "citations": [{"slot": "deck", "locator": {"page": 3}, "quote": null}]})
                .to_string(),
        ),
    ]);
    let output = workspace_check(
        &executor.with_toolset(toolset.clone()),
        &raw,
        input("response", json!("ok")),
    )
    .await
    .expect("the raw canonical answer passes");
    assert_eq!(output.verdict.outcome, VerificationVerdict::Passed);
    assert_eq!(output.verdict.citations, vec![page.clone()]);
    let requests = provider.requests.lock().expect("unpoisoned").clone();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(sent_citation(request), canonical["$defs"]["Citation"]);
    }

    let (executor, provider) = recording(vec![
        read_call(),
        openai_text_response(
            &json!({"outcome": "passed", "reason": "read", "citations": [{"reference": id, "quote": null}]})
                .to_string(),
        ),
    ]);
    let output = workspace_check(
        &executor.with_toolset(toolset),
        &named,
        input("response", json!("ok")),
    )
    .await
    .expect("the named reference resolves");
    assert_eq!(output.verdict.outcome, VerificationVerdict::Passed);
    assert_eq!(output.verdict.citations, vec![page]);
    let requests = provider.requests.lock().expect("unpoisoned").clone();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(
            sent_citation(request),
            json!({"type": "object",
                "properties": {"reference": {"type": "string"}, "quote": {"type": ["string", "null"]}},
                "required": ["reference", "quote"], "additionalProperties": false})
        );
    }
}
