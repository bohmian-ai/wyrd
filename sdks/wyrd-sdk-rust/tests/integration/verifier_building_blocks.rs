//! Verifier building blocks, end to end: one `policy-review` Verifier runs
//! every action kind (`extract`, `agent`, `code`) and every Run check kind
//! (`assert`, `trace`, `agent`, `code`) over an answer, its refund policy
//! PDF, and the trace that produced it; `document-formats` extracts each of
//! the nine extractable formats into its locked output. Drift checks run on
//! schedules in `scheduled_drift_alerts_operator`, `observe_a_run`, and
//! `verify_in_real_time`.
//!
//! The local upstream stands in for the model provider: the refund reader
//! first calls `fs.extract` on its workspace copy of the policy and then answers
//! a 100-dollar limit, the judge passes every answer with a citation unless
//! the answer names a scripted case, and the `tool-review` investigator
//! calls the Card, Bifrost, and code tools at once and then finishes. Scripted
//! answer texts also fail the reader's provider, schema, and deadline and the
//! code step and check; scoped and delegated principals exercise every tool
//! grant. `handbook-desk`'s judges mount an uploaded Artifact
//! and cite the line `fs.read` returned. `quote-desk`'s judge quotes a text
//! file sent as a File and as a registered Artifact's file.

use std::path::{Path, PathBuf};
use std::time::Duration;

use opentelemetry::trace::TraceContextExt as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::TempDir;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use wyrd_ai::bifrost::{BifrostOptions, QueryParam};
use wyrd_ai::cards::CardRef;
use wyrd_ai::state::WyrdState;
use wyrd_ai::verify::{Execution, File, Input, Inputs, Submission};
use wyrd_ai::{
    Bifrost, CallProvenance, Citation, Locator, MediaFormat, RequirementDetails,
    RequirementOutcome, RequirementResult, StepResult, StepStatus, ToolCallRecord, ToolRecipient,
    VerificationDetails, VerificationResult, VerificationVerdict, WyrdClient,
};
use wyrd_spec::auth::TokenAudience;
use wyrd_testing::server::WyrdTestServer;

use crate::action_timeline::service_telemetry;
use crate::local_development::configure_gateway;
use crate::support::{Deployment, declare, fixture, pull};

/// How long a test waits for a queued execution.
const WAIT: Duration = Duration::from_secs(90);

/// The judge's Verdict for an answer naming no scripted case: passed, citing
/// the answer text.
const FOLLOWS: &str = r#"{"outcome":"passed","reason":"within the policy","citations":[{"slot":"answer","locator":{"json_pointer":"/text"}}]}"#;

/// [`FOLLOWS`] as the built-in `verdict` format spells it: that format
/// requires every citation to carry `quote`, here `null` for no highlight.
const FOLLOWS_PLAIN: &str = r#"{"outcome":"passed","reason":"within the policy","citations":[{"slot":"answer","locator":{"json_pointer":"/text"},"quote":null}]}"#;

/// The judge's Verdict for an answer containing `REFUSE-POLICY`: failed,
/// citing the answer text.
const BREAKS: &str = r#"{"outcome":"failed","reason":"contradicts the policy","citations":[{"slot":"answer","locator":{"json_pointer":"/text"}}]}"#;

/// The judge's Verdict for an answer containing `UNCITED`: a pass with no
/// citation, which counts as authored.
const UNCITED: &str = r#"{"outcome":"passed","reason":"trust me","citations":[]}"#;

/// The judge's Verdict for an answer containing `JUDGE-FOREIGN-CITE`: a pass
/// citing a JSON pointer the original answer does not have.
const FOREIGN_CITE: &str = r#"{"outcome":"passed","reason":"see the note","citations":[{"slot":"answer","locator":{"json_pointer":"/note"}}]}"#;

/// The three built-ins the investigator calls, in call order.
const TOOLS: [&str; 3] = ["cards.get", "bifrost.query", "code.run"];

/// The stable code of a permission denial, carried by every denied tool
/// call's error.
const DENIED: &str = "WYRD_PERMISSION_403_DENIED_RBAC";

/// The stable code of a query the caller may make but whose table no grant
/// covers: Card read admits the query surface for managed verification rows,
/// and an ordinary telemetry table still needs its own query grant.
const QUERY_FORBIDDEN: &str = "WYRD_VALA_403_QUERY_FORBIDDEN";

/// The permissions every `tool-review` principal holds: run any Verifier and
/// invoke the gateway its investigator calls the model through.
const VERIFIES: [&str; 2] = ["verifier:run", "gateway:invoke"];

/// The policy every review reads: the support desk's checked-in refund
/// policy.
fn policy() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/support-desk/service/refund-policy.pdf")
}

/// A Chat Completions reply whose assistant `message` is the given object.
pub(crate) fn completion(message: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "chatcmpl-blocks",
        "object": "chat.completion",
        "created": 1,
        "model": "gpt-4o",
        "choices": [{ "index": 0, "finish_reason": "stop", "message": message }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
    }))
}

/// Mount `response` for the refund reader's Chat Completions requests whose
/// answer under review contains `marker`, ahead of the reader's scripted
/// tool turn, which is mounted after it at the same priority.
async fn fail_reader(upstream: &MockServer, marker: &str, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("REFUND RULES"))
        .and(body_string_contains(marker))
        .respond_with(response)
        .with_priority(1)
        .mount(upstream)
        .await;
}

/// One assistant tool call of selected `tool` with JSON `arguments`, as the
/// model returns it: through the `wyrd_tool` control.
pub(crate) fn tool_call(id: &str, tool: &str, arguments: &Value) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": {
            "name": "wyrd_tool",
            "arguments": json!({ "tool": tool, "arguments": arguments }).to_string(),
        },
    })
}

/// Script the investigator: a request that already carries tool results
/// finishes with `{"done": true}`; any other asks for one call of each of
/// [`TOOLS`] in a single turn.
async fn script_investigator(upstream: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("INVESTIGATE"))
        .and(body_string_contains(r#""role":"tool""#))
        .respond_with(completion(
            json!({ "role": "assistant", "content": r#"{"done":true}"# }),
        ))
        .with_priority(1)
        .mount(upstream)
        .await;
    let calls = [
        tool_call(
            "call-card",
            TOOLS[0],
            &json!({ "card_ref": {
                "kind": "Service", "name": "policy-desk", "version": "1.0.0"
            } }),
        ),
        tool_call(
            "call-query",
            TOOLS[1],
            &json!({ "sql": "SELECT name FROM bifrost.traces.spans LIMIT 1", "max_rows": 1 }),
        ),
        tool_call("call-code", TOOLS[2], &json!({ "source": "6 * 7" })),
    ];
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("INVESTIGATE"))
        .respond_with(completion(
            json!({ "role": "assistant", "content": null, "tool_calls": calls }),
        ))
        .with_priority(2)
        .mount(upstream)
        .await;
}

/// The Python a `NESTED` investigation runs through `code.run`: it reads the
/// policy desk's Card, then queries Bifrost; a denied query is caught by its
/// catalog code and repaired with a second Card read. It prints `query
/// <allowed or code> repaired <whether the second read matched the first>`.
const NESTED: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/cards/verifier_building_blocks/programs/nested-investigation.py"
));

/// The Python a `BUDGET` investigation runs: Card reads past the Agent's
/// 128-request allowance, each refusal caught, then a line it never prints.
const BUDGET: &str = "for _ in range(200):
    try:
        await call_tool('cards.get', {'card_ref': {'kind': 'Service', 'name': 'policy-desk', 'version': '1.0.0'}})
    except RuntimeError:
        pass
print('escaped the budget')";

/// The Python a `STALL` investigation runs: one Bifrost query the test
/// server holds after its schema, so the program waits on it until its
/// time limit.
const STALL: &str = "await call_tool('bifrost.query', {'sql': 'SELECT name FROM bifrost.traces.spans LIMIT 1', 'max_rows': 1})
print('the query returned')";

/// Script investigations whose question starts with `marker` to call only
/// `code.run` with `source`; the tool-result turn finishes through
/// [`script_investigator`]'s answer, which is mounted first at the same
/// priority.
async fn script_code(upstream: &MockServer, marker: &str, source: &str) {
    let calls = [tool_call(
        "call-code",
        TOOLS[2],
        &json!({ "source": source }),
    )];
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains(format!("INVESTIGATE: {marker}")))
        .respond_with(completion(
            json!({ "role": "assistant", "content": null, "tool_calls": calls }),
        ))
        .with_priority(1)
        .mount(upstream)
        .await;
}

/// The Python a `CODE` `evidence-reduction` Agent runs through `code.run`:
/// it lists the notes, reads each one, and searches the note over the limit,
/// each call consuming the one before, then prints only the hits and the
/// search's match count.
const REDUCE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/cards/verifier_building_blocks/programs/reduce-notes.py"
));

/// The note over the refund limit, among the twenty `evidence-reduction`
/// reads.
const OVER: &str = "n07";

/// The twenty `evidence-reduction` notes, `n01` to `n20`: each at least
/// 4 KiB of distinct refund history, and only [`OVER`] marked `OVER-LIMIT`.
fn notes() -> Value {
    (1..=20)
        .map(|index| {
            let name = format!("n{index:02}");
            let mark = if name == OVER { "OVER-LIMIT" } else { "within" };
            let text = format!(
                "{name} {mark}: {}",
                format!("refund {index} kept. ").repeat(300)
            );
            (name, json!(text))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// The `evidence-reduction` check's failed Verdict once `request` carries
/// its tool results, with [`OVER`] as data, citing by reference the evidence
/// they returned for that note: the references the `CODE` program printed,
/// or in `DIRECT` mode those of the evidence search's matches.
fn cite_over_limit(request: &wiremock::Request) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
    let mut references = Vec::new();
    for message in body["messages"].as_array().into_iter().flatten() {
        let Some(result) = message["content"]
            .as_str()
            .filter(|_| message["role"] == "tool")
            .and_then(|content| serde_json::from_str::<Value>(content).ok())
        else {
            continue;
        };
        if let Some(output) = result["output"].as_str() {
            let printed: Value = serde_json::from_str(output).unwrap_or(Value::Null);
            references.extend(
                printed["references"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
        let matches = result["matches"].as_array().into_iter().flatten();
        references.extend(matches.map(|found| found["reference"].clone()));
    }
    let citations: Vec<Value> = references
        .into_iter()
        .map(|reference| json!({"reference": reference, "quote": null}))
        .collect();
    let verdict = json!({
        "outcome": "failed", "reason": "one note is over the limit",
        "citations": citations, "data": {"hits": [OVER]},
    });
    completion(json!({ "role": "assistant", "content": verdict.to_string() }))
}

/// Script both `evidence-reduction` Agents in both modes: `DIRECT` asks in
/// one turn for one `fs.read` per note and the evidence search [`REDUCE`]
/// makes, `CODE` for one `code.run` of [`REDUCE`]; either way the tool-result turn answers
/// [`OVER`], the step as its hits and the check through
/// [`cite_over_limit`].
async fn script_reduction(upstream: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("REDUCE-STEP"))
        .and(body_string_contains(r#""role":"tool""#))
        .respond_with(completion(
            json!({ "role": "assistant", "content": json!({"hits": [OVER]}).to_string() }),
        ))
        .with_priority(1)
        .mount(upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("REDUCE-CHECK"))
        .and(body_string_contains(r#""role":"tool""#))
        .respond_with(cite_over_limit)
        .with_priority(1)
        .mount(upstream)
        .await;
    let mut reads: Vec<Value> = (1..=20)
        .map(|index| {
            tool_call(
                &format!("call-read-{index}"),
                "fs.read",
                &json!({"path": format!("/inputs/notes/n{index:02}.json")}),
            )
        })
        .collect();
    reads.push(tool_call(
        "call-search",
        "fs.search",
        &json!({"query": "OVER-LIMIT", "path": format!("/inputs/notes/{OVER}.json"), "view": "evidence"}),
    ));
    let code = [tool_call(
        "call-code",
        TOOLS[2],
        &json!({ "source": REDUCE }),
    )];
    for marker in ["REDUCE-STEP", "REDUCE-CHECK"] {
        for (mode, calls) in [("DIRECT", &reads[..]), ("CODE", &code[..])] {
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .and(body_string_contains(format!("{marker}: {mode}")))
                .respond_with(completion(
                    json!({ "role": "assistant", "content": null, "tool_calls": calls }),
                ))
                .with_priority(1)
                .mount(upstream)
                .await;
        }
    }
}

/// Mount the answer `content` for Chat Completions requests whose body
/// contains `marker`, ranked by `priority` (lower wins).
async fn answer(upstream: &MockServer, marker: &str, content: &str, priority: u8) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains(marker))
        .respond_with(completion(
            json!({ "role": "assistant", "content": content }),
        ))
        .with_priority(priority)
        .mount(upstream)
        .await;
}

/// The `scored-judge`'s custom data for an answer naming no scripted case.
static SCORED: std::sync::LazyLock<Value> =
    std::sync::LazyLock::new(|| json!({"score": 0.9, "category": "refund"}));

/// Mount the `scored-judge`'s reply to prompts containing both `SCORE:` and
/// `marker`: a pass citing the answer text, carrying `data`.
async fn score(upstream: &MockServer, marker: &str, data: &Value, priority: u8) {
    let verdict = json!({
        "outcome": "passed", "reason": "scored", "data": data,
        "citations": [{"slot": "answer", "locator": {"json_pointer": "/text"}, "quote": null}],
    });
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("SCORE:"))
        .and(body_string_contains(marker))
        .respond_with(completion(
            json!({ "role": "assistant", "content": verdict.to_string() }),
        ))
        .with_priority(priority)
        .mount(upstream)
        .await;
}

/// The `policy-review` inputs: an answer with `text` offering `refund`
/// dollars, the refund policy, and the trace that produced it, when there is
/// one.
fn review(text: &str, refund: u32, trace: Option<&str>) -> Inputs {
    let mut inputs = vec![
        (
            "answer",
            Input::from(json!({ "text": text, "refund": refund })),
        ),
        ("policy", Input::from(File::path(policy()))),
    ];
    if let Some(trace) = trace {
        inputs.push(("trace", Input::from(json!(trace))));
    }
    Inputs::named(inputs)
}

/// The citation of the answer's text, which every cited Verdict of the
/// story names.
///
/// # Panics
/// Panics when `answer` is not a slot name.
fn answer_text() -> [Citation; 1] {
    [Citation {
        slot: "answer".parse().expect("slot name"),
        locator: Some(Locator::JsonPointer("/text".to_owned())),
        quote: None,
    }]
}

/// The requirement `id` of `result`.
///
/// # Panics
/// Panics when the result has no such requirement.
pub(crate) fn requirement<'a>(result: &'a VerificationResult, id: &str) -> &'a RequirementResult {
    result
        .outcome
        .requirements
        .iter()
        .find(|requirement| requirement.id.as_str() == id)
        .unwrap_or_else(|| panic!("requirement {id}: {result:#?}"))
}

/// The step `id` of `result`, read from its explicitly requested details.
///
/// # Panics
/// Panics when the details do not read or have no such step.
pub(crate) async fn step(
    deployment: &Deployment,
    result: &VerificationResult,
    id: &str,
) -> StepResult {
    let details = deployment.details(result.execution_id).await;
    details
        .outcome
        .steps
        .into_iter()
        .find(|step| step.id.as_str() == id)
        .unwrap_or_else(|| panic!("step {id}: {result:#?}"))
}

/// The step `id` of `details`.
///
/// # Panics
/// Panics when the details have no such step.
fn detailed_step<'a>(details: &'a VerificationDetails, id: &str) -> &'a StepResult {
    details
        .outcome
        .steps
        .iter()
        .find(|step| step.id.as_str() == id)
        .unwrap_or_else(|| panic!("step {id}: {details:#?}"))
}

/// The requirement `id` of `details`, with the records of its check.
///
/// # Panics
/// Panics when the details have no such requirement.
fn checked<'a>(details: &'a VerificationDetails, id: &str) -> &'a RequirementDetails {
    details
        .outcome
        .requirements
        .iter()
        .find(|requirement| requirement.result.id.as_str() == id)
        .unwrap_or_else(|| panic!("requirement {id}: {details:#?}"))
}

/// One retained result's subject and actor.
#[derive(Debug, PartialEq, Deserialize)]
struct Attribution {
    /// The principal the result was for.
    sub_principal_id: String,
    /// The principal that requested it.
    act_principal_id: String,
}

/// The policy desk deployment: a verification-capable server whose gateway
/// deploys `gpt-4o` on the local upstream, with `policy-desk` registered and
/// hydrated and acting as its own Card-scoped key.
struct PolicyDesk {
    /// The deployment.
    deployment: Deployment,
    /// The local model upstream.
    upstream: MockServer,
    /// The Card bundle, which every state loads from.
    bundle: TempDir,
    /// The registered `policy-desk` Service.
    root: CardRef,
    /// The Service's own client.
    client: WyrdClient,
    /// The hydrated Service.
    state: WyrdState,
}

impl PolicyDesk {
    /// Start the upstream and the server, deploy `openai` on the upstream,
    /// declare and pull `policy-desk`, and load it as its own key.
    ///
    /// # Panics
    /// Panics when a setup step fails.
    async fn start() -> Self {
        let upstream = MockServer::start().await;
        fail_reader(&upstream, "PROVIDER-DOWN", ResponseTemplate::new(500)).await;
        fail_reader(
            &upstream,
            "OFF-SCHEMA",
            completion(json!({ "role": "assistant", "content": r#"{"wrong":1}"# })),
        )
        .await;
        fail_reader(
            &upstream,
            "SLOW-READER",
            completion(json!({ "role": "assistant", "content": r#"{"max_refund":100}"# }))
                .set_delay(Duration::from_secs(15)),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("REFUND RULES"))
            .respond_with(completion(json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call-read-policy",
                    "type": "function",
                    "function": {
                        "name": "wyrd_tool",
                        "arguments": json!({
                            "tool": "fs.extract",
                            "arguments": {"path": "/inputs/policy.pdf", "output_path": "/work/policy.json"},
                        })
                        .to_string(),
                    },
                }],
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&upstream)
            .await;
        answer(&upstream, "REFUND RULES", r#"{"max_refund":100}"#, 2).await;
        answer(&upstream, "REFUSE-POLICY", BREAKS, 3).await;
        answer(&upstream, "UNCITED", UNCITED, 3).await;
        answer(&upstream, "JUDGE-MALFORMED", "not a verdict", 3).await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("JUDGE-REPAIRED"))
            .and(body_string_contains("was not accepted"))
            .respond_with(completion(
                json!({ "role": "assistant", "content": FOLLOWS }),
            ))
            .with_priority(2)
            .mount(&upstream)
            .await;
        answer(&upstream, "JUDGE-REPAIRED", "not a verdict", 3).await;
        answer(&upstream, "JUDGE-FOREIGN-CITE", FOREIGN_CITE, 3).await;
        script_investigator(&upstream).await;
        for (marker, source) in [("NESTED", NESTED), ("BUDGET", BUDGET), ("STALL", STALL)] {
            script_code(&upstream, marker, source).await;
        }
        script_reduction(&upstream).await;
        answer(&upstream, "Claim:", FOLLOWS, 4).await;
        answer(&upstream, "Judge whether", FOLLOWS_PLAIN, 4).await;
        score(
            &upstream,
            "BAD-DATA",
            &json!({"score": "high", "category": "refund"}),
            2,
        )
        .await;
        score(
            &upstream,
            "HUGE-DATA",
            &json!({"score": 0.9, "category": "x".repeat(70_000)}),
            2,
        )
        .await;
        score(&upstream, "SCORE:", &SCORED, 3).await;
        let deployment = Deployment::start_with(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(
                    upstream.uri().parse().expect("upstream URL parses"),
                ),
        )
        .await;
        configure_gateway(&deployment.admin()).await;
        let cards = deployment.cards().await;
        let desk = declare(&cards, "cards/verifier_building_blocks/policy-desk.yaml").await;
        let bundle = pull(&cards, &desk.root).await;
        let client = deployment.service_client(&desk.root).await;
        let state = WyrdState::from_path_with(bundle.path().join("bundle"), client.clone())
            .expect("bundle loads offline");
        state.start_bifrost().await.expect("Bifrost starts");
        Self {
            deployment,
            upstream,
            bundle,
            root: desk.root,
            client,
            state,
        }
    }

    /// Verify `inputs` with `policy-review` now.
    ///
    /// # Panics
    /// Panics when the verify is refused.
    async fn review(&self, inputs: Inputs) -> VerificationResult {
        self.state
            .run()
            .observe()
            .verify("policy-review", inputs)
            .await
            .expect("the review runs")
    }

    /// Submit `text` to `scored-review` and return its queued execution.
    ///
    /// # Panics
    /// Panics when the submission is refused or records instead of queuing.
    async fn submit_scored(&self, text: &str) -> Execution {
        match self
            .state
            .run()
            .observe()
            .submit("scored-review", json!({ "text": text }))
            .await
            .expect("the review is submitted")
        {
            Submission::Queued(execution) => execution,
            Submission::Recorded => panic!("Run evidence queues an execution"),
        }
    }

    /// How many `scored-judge` calls the upstream has received.
    ///
    /// # Panics
    /// Panics when the upstream does not record requests.
    async fn scored_calls(&self) -> usize {
        self.upstream
            .received_requests()
            .await
            .expect("the upstream records requests")
            .iter()
            .filter(|request| String::from_utf8_lossy(&request.body).contains("SCORE:"))
            .count()
    }

    /// Export a span named `outer`, carrying `policy_id`, with one child
    /// named `inner` started inside it, as the Service; wait until both are
    /// stored and return the trace ID as 32 hex characters.
    ///
    /// Stored spans order by start time, so `outer` is the trace document's
    /// `spans[0]` and `inner` its `spans[1]`.
    ///
    /// # Panics
    /// Panics when the spans do not export or are not both stored.
    async fn record_trace(&self, [outer, inner]: [&str; 2], policy_id: &str) -> String {
        let (dispatch, provider) = service_telemetry(&self.client);
        let trace = tracing::dispatcher::with_default(&dispatch, || {
            let span = tracing::info_span!("lookup", otel.name = %outer, policy_id = %policy_id);
            span.in_scope(|| tracing::info_span!("draft", otel.name = %inner).in_scope(|| ()));
            span.context().span().span_context().trace_id().to_string()
        });
        tokio::task::block_in_place(|| provider.force_flush()).expect("the spans export");
        assert_eq!(
            self.deployment.timeline(&trace).await.len(),
            2,
            "both spans are stored"
        );
        trace
    }

    /// The hydrated Service, loaded with its server calls fixed to `client`
    /// and Bifrost not started.
    ///
    /// # Panics
    /// Panics when the bundle does not load.
    fn state_as(&self, client: WyrdClient) -> WyrdState {
        WyrdState::from_path_with(self.bundle.path().join("bundle"), client)
            .expect("bundle loads offline")
    }

    /// Ask the investigator `question` with `tool-review` now, as `client`.
    ///
    /// # Panics
    /// Panics when the verify is refused.
    async fn investigate(&self, client: WyrdClient, question: &str) -> VerificationResult {
        self.state_as(client)
            .run()
            .observe()
            .verify("tool-review", json!(question))
            .await
            .expect("the investigation runs")
    }

    /// Assert the investigation of `question` finished after calling each of
    /// [`TOOLS`] once, in order, where exactly the `allowed` calls returned
    /// output and every other call was denied and returned nothing: a denied
    /// `bifrost.query` carries `query_denial`, any other [`DENIED`].
    /// nothing. The model's tool turn shows the policy desk's Card only when
    /// the Card read was allowed.
    ///
    /// # Panics
    /// Panics when the step, a call, or the model's tool turn differs.
    async fn assert_tools(
        &self,
        result: &VerificationResult,
        question: &str,
        allowed: &[&str],
        query_denial: &str,
    ) {
        let investigate = step(&self.deployment, result, "investigate").await;
        assert_eq!(investigate.status, StepStatus::Succeeded, "{question}");
        let called: Vec<Value> = investigate
            .tool_calls
            .iter()
            .map(|call| serde_json::to_value(&call.tool).expect("the tool serializes"))
            .collect();
        assert_eq!(called, TOOLS.map(|tool| json!(tool)), "{question}");
        for (call, tool) in investigate.tool_calls.iter().zip(TOOLS) {
            if allowed.contains(&tool) {
                assert!(call.error.is_none(), "{question} {tool}: {call:?}");
                assert!(call.output_sha256.is_some(), "{question} {tool}");
                assert!(call.returned_bytes > 0, "{question} {tool}");
            } else {
                assert!(
                    call.error.as_deref().is_some_and(|error| {
                        error.contains(if tool == TOOLS[1] {
                            query_denial
                        } else {
                            DENIED
                        })
                    }),
                    "{question} {tool}: {call:?}"
                );
                assert_eq!(
                    (call.output_sha256.as_ref(), call.returned_bytes),
                    (None, 0),
                    "{question} {tool}"
                );
            }
        }
        let turn = self
            .upstream
            .received_requests()
            .await
            .expect("the upstream records requests")
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .find(|body| body.contains(question) && body.contains(r#""role":"tool""#))
            .expect("the model received the tool results");
        assert_eq!(
            turn.contains("document-formats"),
            allowed.contains(&TOOLS[0]),
            "{question}: the Card reaches the model only when its read is allowed"
        );
    }

    /// Assert the `NESTED` investigation `question` made one model-visible
    /// `code.run` call whose nested calls, recorded for `code` in start
    /// order, are `children` as (tool, allowed), each denied one carrying
    /// [`QUERY_FORBIDDEN`] and returning nothing, and that the model received only
    /// the program's `printed` line.
    ///
    /// # Panics
    /// Panics when the step, a record, or the model's tool turn differs.
    async fn assert_nested(
        &self,
        result: &VerificationResult,
        question: &str,
        children: &[(&str, bool)],
        printed: &str,
    ) {
        let investigate = step(&self.deployment, result, "investigate").await;
        assert_eq!(investigate.status, StepStatus::Succeeded, "{question}");
        let records: Vec<(Value, Value, bool)> = investigate
            .tool_calls
            .iter()
            .map(|call| {
                assert_eq!(
                    call.error.is_some(),
                    call.output_sha256.is_none() && call.returned_bytes == 0,
                    "{question}: {call:?}"
                );
                assert!(
                    call.error
                        .as_deref()
                        .is_none_or(|error| error.contains(QUERY_FORBIDDEN)),
                    "{question}: {call:?}"
                );
                (
                    serde_json::to_value(call.recipient).expect("the recipient serializes"),
                    serde_json::to_value(&call.tool).expect("the tool serializes"),
                    call.error.is_none(),
                )
            })
            .collect();
        let expected: Vec<(Value, Value, bool)> = [(json!("model"), json!(TOOLS[2]), true)]
            .into_iter()
            .chain(
                children
                    .iter()
                    .map(|(tool, allowed)| (json!("code"), json!(tool), *allowed)),
            )
            .collect();
        assert_eq!(records, expected, "{question}");
        let turn = self
            .upstream
            .received_requests()
            .await
            .expect("the upstream records requests")
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .find(|body| body.contains(question) && body.contains(r#""role":"tool""#))
            .expect("the model received the tool results");
        assert!(turn.contains(printed), "{question}: {turn}");
        assert!(
            !turn.contains("document-formats"),
            "{question}: a nested Card read never reaches the model"
        );
    }
}

/// A conforming answer with its policy and lookup trace passes: the extract,
/// Agent, and code steps succeed in plan order and feed the assertion,
/// trace, Agent, and code checks, each with its evidence and provenance.
///
/// # Panics
/// Panics when the review is refused or any step or requirement differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn policy_review_runs_every_action_and_check_kind() {
    let desk = PolicyDesk::start().await;
    let trace = desk
        .record_trace(["lookup-policy", "draft-answer"], "refunds")
        .await;

    let result = desk
        .review(review("Refunds follow our policy.", 50, Some(&trace)))
        .await;

    assert_eq!(
        result.outcome.verdict,
        VerificationVerdict::Passed,
        "{result:#?}"
    );
    assert_eq!(result.subject, desk.root);
    let text = step(&desk.deployment, &result, "policy-text").await;
    assert_eq!(text.status, StepStatus::Succeeded);
    assert_eq!(
        text.output.as_ref().map(|output| &output["format"]),
        Some(&json!("pdf"))
    );
    assert!(matches!(
        text.provenance,
        Some(CallProvenance::Extract { .. })
    ));
    let rules = step(&desk.deployment, &result, "refund-rules").await;
    assert_eq!(
        (rules.status, rules.output.as_ref()),
        (StepStatus::Succeeded, Some(&json!({ "max_refund": 100 })))
    );
    let tools: Vec<Value> = rules
        .tool_calls
        .iter()
        .map(|call| serde_json::to_value(&call.tool).expect("the tool serializes"))
        .collect();
    assert_eq!(tools, [json!("fs.extract")]);
    let facts = step(&desk.deployment, &result, "answer-facts").await;
    assert_eq!(
        (facts.status, facts.output.as_ref()),
        (
            StepStatus::Succeeded,
            Some(&json!({ "within_limit": true }))
        )
    );
    assert!(matches!(
        facts.provenance,
        Some(CallProvenance::Code { .. })
    ));
    for id in [
        "policy-has-text",
        "limit-found",
        "refund-within-limit",
        "policy-looked-up",
        "answer-drafted-after-lookup",
        "lookup-read-refunds",
        "follows-policy",
        "names-the-policy",
    ] {
        assert_eq!(
            requirement(&result, id).outcome,
            RequirementOutcome::Passed,
            "{id}"
        );
    }
    let cited = answer_text();
    assert_eq!(requirement(&result, "follows-policy").citations, cited);
    assert_eq!(requirement(&result, "names-the-policy").citations, cited);
    let judged = desk
        .upstream
        .received_requests()
        .await
        .expect("the upstream records requests");
    let judge = judged
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .find(|body| body.contains("Claim:"))
        .expect("the judge was asked");
    assert!(
        !judge.contains("\"tools\""),
        "the judge is offered no tools: {judge}"
    );
    desk.deployment.shutdown().await;
}

/// A refund over the policy limit fails the deterministic assertion on the
/// code step's output, and with it the review.
///
/// # Panics
/// Panics when the review is refused or the outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn refund_over_the_limit_fails_the_assertion() {
    let desk = PolicyDesk::start().await;

    let result = desk
        .review(review("Refunds follow our policy.", 500, None))
        .await;

    assert_eq!(result.outcome.verdict, VerificationVerdict::Failed);
    let over = requirement(&result, "refund-within-limit");
    assert_eq!(
        (over.outcome, over.actual.as_ref()),
        (RequirementOutcome::Failed, Some(&json!(false)))
    );
    desk.deployment.shutdown().await;
}

/// The judge failing the answer fails `follows-policy`, citing the answer.
///
/// # Panics
/// Panics when the review is refused or the outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn judge_verdict_fails_the_agent_check() {
    let desk = PolicyDesk::start().await;

    let result = desk
        .review(review(
            "REFUSE-POLICY: no refunds, policy or not.",
            50,
            None,
        ))
        .await;

    let judged = requirement(&result, "follows-policy");
    assert_eq!(judged.outcome, RequirementOutcome::Failed);
    assert_eq!(judged.citations.len(), 1, "{judged:?}");
    assert_eq!(result.outcome.verdict, VerificationVerdict::Failed);
    desk.deployment.shutdown().await;
}

/// A judge that passes without citing evidence passes `follows-policy` as
/// authored, with no citations and the judge's reason; a pass is never
/// rewritten for lacking one.
///
/// # Panics
/// Panics when the review is refused or the uncited pass is rewritten.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn uncited_judge_verdict_passes_as_authored() {
    let desk = PolicyDesk::start().await;

    let result = desk
        .review(review("UNCITED: refunds follow our policy.", 50, None))
        .await;

    let judged = requirement(&result, "follows-policy");
    assert_eq!(
        (
            judged.outcome,
            judged.reason.as_str(),
            judged.citations.len()
        ),
        (RequirementOutcome::Passed, "trust me", 0),
        "{judged:?}"
    );
    desk.deployment.shutdown().await;
}

/// A code check that raises cannot pass its requirement or the review.
///
/// # Panics
/// Panics when the review is refused or the raised check counts as a pass.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn raising_code_check_cannot_pass() {
    let desk = PolicyDesk::start().await;

    let result = desk.review(review("raise", 50, None)).await;

    assert_ne!(
        requirement(&result, "names-the-policy").outcome,
        RequirementOutcome::Passed
    );
    assert_ne!(result.outcome.verdict, VerificationVerdict::Passed);
    desk.deployment.shutdown().await;
}

/// A code step that reaches outside its sandbox fails, and the assertion
/// that depends on its output cannot pass.
///
/// # Panics
/// Panics when the review is refused, the step succeeds, or the dependent
/// requirement passes.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn forbidden_code_access_cannot_pass_dependent_work() {
    let desk = PolicyDesk::start().await;

    let result = desk.review(review("read the host", 50, None)).await;

    assert_eq!(
        step(&desk.deployment, &result, "answer-facts").await.status,
        StepStatus::Failed
    );
    assert_ne!(
        requirement(&result, "refund-within-limit").outcome,
        RequirementOutcome::Passed
    );
    assert_ne!(result.outcome.verdict, VerificationVerdict::Passed);
    desk.deployment.shutdown().await;
}

/// A trace whose first span is not the policy lookup fails the trace check;
/// an omitted trace leaves it inconclusive, never passed.
///
/// # Panics
/// Panics when a review is refused or a trace outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn trace_check_fails_a_guess_and_needs_its_trace() {
    let desk = PolicyDesk::start().await;
    let guessed = desk
        .record_trace(["guess-policy", "draft-answer"], "refunds")
        .await;

    let failed = desk
        .review(review("Refunds follow our policy.", 50, Some(&guessed)))
        .await;
    let untraced = desk
        .review(review("Refunds follow our policy.", 50, None))
        .await;

    assert_eq!(
        requirement(&failed, "policy-looked-up").outcome,
        RequirementOutcome::Failed
    );
    assert_eq!(
        requirement(&untraced, "policy-looked-up").outcome,
        RequirementOutcome::Inconclusive
    );
    assert_ne!(untraced.outcome.verdict, VerificationVerdict::Passed);
    desk.deployment.shutdown().await;
}

/// A review without its required policy is inconclusive, never passed.
///
/// # Panics
/// Panics when the review is refused or the verdict differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn missing_policy_is_inconclusive() {
    let desk = PolicyDesk::start().await;

    let result = desk
        .review(Inputs::named([(
            "answer",
            json!({ "text": "Refunds follow our policy.", "refund": 50 }),
        )]))
        .await;

    assert_eq!(result.outcome.verdict, VerificationVerdict::Inconclusive);
    desk.deployment.shutdown().await;
}

/// Bytes declared as a PDF that are not one fail the extract step, and no
/// work that depends on it passes.
///
/// # Panics
/// Panics when the review is refused, the step succeeds, or the review
/// passes.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn malformed_policy_cannot_pass() {
    let desk = PolicyDesk::start().await;

    let result = desk
        .review(Inputs::named([
            (
                "answer",
                Input::from(json!({ "text": "Refunds follow our policy.", "refund": 50 })),
            ),
            (
                "policy",
                Input::from(File::bytes(b"not a pdf".to_vec()).with_format(MediaFormat::Pdf)),
            ),
        ]))
        .await;

    assert_eq!(
        step(&desk.deployment, &result, "policy-text").await.status,
        StepStatus::Failed
    );
    assert_ne!(
        requirement(&result, "policy-has-text").outcome,
        RequirementOutcome::Passed
    );
    assert_ne!(result.outcome.verdict, VerificationVerdict::Passed);
    desk.deployment.shutdown().await;
}

/// A policy above the slot's 64 KiB `max_bytes` is refused before any
/// upload or execution.
///
/// # Panics
/// Panics when the review is not refused with the stable code or the
/// upstream was called.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn oversized_policy_is_refused_locally() {
    let desk = PolicyDesk::start().await;

    let refused = desk
        .state
        .run()
        .observe()
        .verify(
            "policy-review",
            Inputs::named([
                (
                    "answer",
                    Input::from(json!({ "text": "Refunds follow our policy.", "refund": 50 })),
                ),
                (
                    "policy",
                    Input::from(File::bytes(vec![b'%'; 65_537]).with_format(MediaFormat::Pdf)),
                ),
            ]),
        )
        .await
        .expect_err("the policy exceeds max_bytes");

    assert_eq!(refused.code(), "WYRD_VERIFICATION_413_INPUT_TOO_LARGE");
    assert!(
        desk.upstream
            .received_requests()
            .await
            .expect("the upstream records requests")
            .is_empty(),
        "nothing ran"
    );
    desk.deployment.shutdown().await;
}

/// A review submitted in the background uploads its policy, queues, and is
/// read back by its execution ID from a handle rebuilt with the Service's
/// client.
///
/// # Panics
/// Panics when the submission is not queued or a wait fails or differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn submitted_review_is_judged_in_the_background() {
    let desk = PolicyDesk::start().await;

    let Submission::Queued(execution) = desk
        .state
        .run()
        .observe()
        .submit(
            "policy-review",
            review("Refunds follow our policy.", 500, None),
        )
        .await
        .expect("the review is submitted")
    else {
        panic!("Run evidence queues an execution");
    };
    let resumed = Execution::connect_with(*execution.id(), &desk.client)
        .await
        .expect("the handle rebuilds from its ID");
    let result = resumed.wait(WAIT).await.expect("the review settles");
    let status = resumed.status().await.expect("the settled status reads");

    assert_eq!(
        status.result.as_ref(),
        Some(&result),
        "status carries the result wait returned"
    );
    assert!(status.error.is_none());
    assert_eq!(result.outcome.verdict, VerificationVerdict::Failed);
    assert_eq!(
        requirement(&result, "refund-within-limit").outcome,
        RequirementOutcome::Failed
    );
    desk.deployment.shutdown().await;
}

/// A submitted File's settled status reads back the result wait returned,
/// with the original File declaration as its evidence.
///
/// # Panics
/// Panics when the submission is refused or the readback differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn stored_evidence_readback_uses_canonical_records() {
    let desk = PolicyDesk::start().await;
    let bytes = b"a,b\n5,6".to_vec();
    let Submission::Queued(execution) = desk
        .state
        .run()
        .observe()
        .submit(
            "document-formats",
            File::bytes(bytes.clone()).with_format(MediaFormat::Csv),
        )
        .await
        .expect("the File is submitted")
    else {
        panic!("Run evidence queues an execution");
    };
    let result = execution.wait(WAIT).await.expect("the File settles");
    let status = execution.status().await.expect("the settled status reads");

    assert_eq!(status.result.as_ref(), Some(&result));
    let details = execution.details().await.expect("the details read");
    assert_eq!(details.clone().compact(), result);
    let evidence = serde_json::to_value(&details.outcome.evidence).expect("evidence encodes");
    let declarations: Vec<&Value> = evidence
        .as_object()
        .expect("evidence is by slot")
        .values()
        .collect();
    assert_eq!(
        declarations,
        [&json!({
            "kind": "file",
            "sha256": wyrd_spec::auth::Sha256Hex::digest(&bytes).to_string(),
            "size_bytes": bytes.len(),
            "format": "csv",
        })],
        "{evidence}"
    );
    desk.deployment.shutdown().await;
}

/// Each of the nine extractable formats extracts into its exact locked
/// output, which the downstream assertion consumes.
///
/// # Panics
/// Panics when a document is refused or its output or requirement differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn every_format_extracts_its_locked_output() {
    let desk = PolicyDesk::start().await;
    let documents = [
        (
            "sample.pdf",
            json!({"format": "pdf", "pages": [{"number": 1, "text": "Refunds"}]}),
        ),
        (
            "sample.pptx",
            json!({"format": "pptx", "slides": [{"number": 1, "title": null, "paragraphs": ["a"],
                   "tables": [{"rows": [["x", ""]]}], "notes": ""}]}),
        ),
        (
            "sample.docx",
            json!({"format": "docx", "blocks": [
                {"kind": "paragraph", "text": "Refund policy", "style": "Heading1"},
                {"kind": "table", "rows": [["Window", "Days"], ["Standard", "30"]]}]}),
        ),
        (
            "sample.xlsx",
            json!({"format": "xlsx", "sheets": [{"name": "Refunds", "cells": [
                {"address": "A1", "value": "Days", "formula": null, "error": null},
                {"address": "B2", "value": 30, "formula": null, "error": null},
                {"address": "C3", "value": null, "formula": "=1/0", "error": "#DIV/0!"},
                {"address": "D4", "value": true, "formula": null, "error": null}]}]}),
        ),
        (
            "sample.csv",
            json!({"format": "csv", "rows": [["a", "b"], ["1", "2"]]}),
        ),
        (
            "sample.json",
            json!({"format": "json", "value": {"nested": [1, null]}}),
        ),
        ("sample.txt", json!({"format": "text", "text": ""})),
        (
            "sample.md",
            json!({"format": "markdown", "text": "# Title"}),
        ),
        ("sample.html", json!({"format": "html", "text": "<p>x</p>"})),
    ];

    for (name, expected) in documents {
        let result = desk
            .state
            .run()
            .observe()
            .verify(
                "document-formats",
                File::path(fixture(&format!(
                    "cards/verifier_building_blocks/samples/{name}"
                ))),
            )
            .await
            .unwrap_or_else(|error| panic!("{name} is read: {error}"));
        assert_eq!(
            step(&desk.deployment, &result, "read")
                .await
                .output
                .as_ref(),
            Some(&expected),
            "{name}"
        );
        assert_eq!(
            requirement(&result, "extracted").outcome,
            RequirementOutcome::Passed,
            "{name}"
        );
    }
    desk.deployment.shutdown().await;
}

/// A reader whose provider fails, whose answer breaks its declared output
/// schema, or that outlives its step's five-second deadline fails its step:
/// the code step needing its rules is skipped, every requirement depending
/// on them is inconclusive, and with no other failure the review is
/// inconclusive, never failed or passed.
///
/// # Panics
/// Panics when a review is refused or a step, requirement, or verdict
/// differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn failed_reader_leaves_its_dependents_inconclusive() {
    let desk = PolicyDesk::start().await;

    for marker in ["PROVIDER-DOWN", "OFF-SCHEMA", "SLOW-READER"] {
        let result = desk
            .review(review(
                &format!("{marker}: refunds follow our policy."),
                50,
                None,
            ))
            .await;

        let rules = step(&desk.deployment, &result, "refund-rules").await;
        assert_eq!(rules.status, StepStatus::Failed, "{marker}: {rules:?}");
        assert!(rules.reason.is_some(), "{marker}: the failure says why");
        assert_eq!(
            step(&desk.deployment, &result, "answer-facts").await.status,
            StepStatus::Skipped,
            "{marker}"
        );
        for id in ["limit-found", "refund-within-limit", "follows-policy"] {
            assert_eq!(
                requirement(&result, id).outcome,
                RequirementOutcome::Inconclusive,
                "{marker} {id}"
            );
        }
        assert_eq!(
            result.outcome.verdict,
            VerificationVerdict::Inconclusive,
            "{marker}"
        );
    }
    desk.deployment.shutdown().await;
}

/// A code step that raises or outlives its five-second deadline fails with
/// its reason, and the assertion on its output is inconclusive, never
/// passed.
///
/// # Panics
/// Panics when a review is refused or the step or requirement differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn failed_code_step_leaves_its_assertion_inconclusive() {
    let desk = PolicyDesk::start().await;

    for text in ["fail the facts", "spin the facts"] {
        let result = desk.review(review(text, 50, None)).await;

        let facts = step(&desk.deployment, &result, "answer-facts").await;
        assert_eq!(facts.status, StepStatus::Failed, "{text}: {facts:?}");
        assert!(facts.reason.is_some(), "{text}: the failure says why");
        assert_eq!(
            requirement(&result, "refund-within-limit").outcome,
            RequirementOutcome::Inconclusive,
            "{text}"
        );
        assert_ne!(
            result.outcome.verdict,
            VerificationVerdict::Passed,
            "{text}"
        );
    }
    desk.deployment.shutdown().await;
}

/// Span order and attributes are judged on the stored trace: a draft
/// recorded before its lookup fails both order requirements while its
/// `policy_id` still passes, and a lookup of another policy fails only the
/// attribute requirement.
///
/// # Panics
/// Panics when a review is refused or a trace outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn trace_check_judges_span_order_and_attributes() {
    let desk = PolicyDesk::start().await;
    let reversed = desk
        .record_trace(["draft-answer", "lookup-policy"], "refunds")
        .await;
    let shipping = desk
        .record_trace(["lookup-policy", "draft-answer"], "shipping")
        .await;

    let cases = [
        (
            reversed,
            [
                RequirementOutcome::Failed,
                RequirementOutcome::Failed,
                RequirementOutcome::Passed,
            ],
        ),
        (
            shipping,
            [
                RequirementOutcome::Passed,
                RequirementOutcome::Passed,
                RequirementOutcome::Failed,
            ],
        ),
    ];
    for (trace, expected) in cases {
        let result = desk
            .review(review("Refunds follow our policy.", 50, Some(&trace)))
            .await;

        let judged = [
            "policy-looked-up",
            "answer-drafted-after-lookup",
            "lookup-read-refunds",
        ]
        .map(|id| requirement(&result, id).outcome);
        assert_eq!(judged, expected, "{trace}");
        assert_eq!(result.outcome.verdict, VerificationVerdict::Failed);
    }
    desk.deployment.shutdown().await;
}

/// A judge whose output is not a closed Verdict leaves `follows-policy`
/// inconclusive with its reason, never a pass. A pass citing a location the
/// original answer does not have keeps its judgment: the bad reference is
/// rejected with its reason, visible in the result and its details, and is
/// never accepted as evidence.
///
/// # Panics
/// Panics when a review is refused, the judged outcome differs, or the
/// rejected citation is missing or accepted.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn invalid_judge_verdicts_are_inconclusive() {
    let desk = PolicyDesk::start().await;

    let result = desk
        .review(review(
            "JUDGE-MALFORMED: refunds follow our policy.",
            50,
            None,
        ))
        .await;
    let malformed = requirement(&result, "follows-policy");
    assert_eq!(
        malformed.outcome,
        RequirementOutcome::Inconclusive,
        "{malformed:?}"
    );
    assert!(
        malformed
            .reason
            .contains("WYRD_AGENT_422_STRUCTURED_INVALID")
            && !malformed.reason.contains("not a verdict"),
        "{malformed:?}"
    );
    assert_eq!(result.outcome.verdict, VerificationVerdict::Inconclusive);

    let result = desk
        .review(review(
            "JUDGE-FOREIGN-CITE: refunds follow our policy.",
            50,
            None,
        ))
        .await;
    let foreign = Citation {
        slot: "answer".parse().expect("slot name"),
        locator: Some(Locator::JsonPointer("/note".to_owned())),
        quote: None,
    };
    let judged = requirement(&result, "follows-policy");
    assert_eq!(
        (
            judged.outcome,
            judged.reason.as_str(),
            judged.citations.len()
        ),
        (RequirementOutcome::Passed, "see the note", 0),
        "{judged:?}"
    );
    let details = desk.deployment.details(result.execution_id).await;
    for rejected in [
        &judged.rejected_citations,
        &checked(&details, "follows-policy")
            .result
            .rejected_citations,
    ] {
        let [rejected] = &rejected[..] else {
            panic!("one rejected citation: {rejected:?}");
        };
        assert_eq!(rejected.citation, foreign);
        assert!(rejected.reason.contains("has no location"), "{rejected:?}");
    }
    desk.deployment.shutdown().await;
}

/// A judge answering outside its response schema is asked to correct its
/// reply within its iteration budget, and the corrected Verdict judges
/// `follows-policy`.
///
/// # Panics
/// Panics when the review is refused, the repair turn is missing, or the
/// corrected Verdict does not pass citing the answer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn judge_repairs_an_invalid_verdict() {
    let desk = PolicyDesk::start().await;

    let result = desk
        .review(review(
            "JUDGE-REPAIRED: refunds follow our policy.",
            50,
            None,
        ))
        .await;

    let judged = requirement(&result, "follows-policy");
    assert_eq!(judged.outcome, RequirementOutcome::Passed, "{judged:?}");
    assert_eq!(judged.citations, answer_text());
    let asked: Vec<String> = desk
        .upstream
        .received_requests()
        .await
        .expect("the upstream records requests")
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .filter(|body| body.contains("JUDGE-REPAIRED") && body.contains("Rules:"))
        .collect();
    assert_eq!(asked.len(), 2, "one repair");
    assert!(asked[1].contains("was not accepted"), "{}", asked[1]);
    desk.deployment.shutdown().await;
}

/// The code check's valid failed Verdict fails `names-the-policy` citing the
/// answer; a citation of a slot the Verifier declares no input for is
/// rejected with its reason without changing the code's judgment; a
/// malformed Verdict, forbidden host access, and a check outliving the code
/// deadline are each inconclusive with their reason.
///
/// # Panics
/// Panics when a review is refused or a code-check outcome differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn code_check_fails_with_citations_and_is_inconclusive_otherwise() {
    let desk = PolicyDesk::start().await;

    let failed = desk.review(review("Refunds are fine.", 50, None)).await;
    let named = requirement(&failed, "names-the-policy");
    assert_eq!(
        (named.outcome, &named.citations[..]),
        (RequirementOutcome::Failed, &answer_text()[..])
    );
    assert_eq!(failed.outcome.verdict, VerificationVerdict::Failed);

    let foreign = desk.review(review("CODE-FOREIGN-CITE", 50, None)).await;
    let named = requirement(&foreign, "names-the-policy");
    assert_eq!(
        (named.outcome, named.citations.len()),
        (RequirementOutcome::Passed, 0),
        "{named:?}"
    );
    let [rejected] = &named.rejected_citations[..] else {
        panic!("one rejected citation: {named:?}");
    };
    assert_eq!(
        (rejected.citation.slot.as_str(), rejected.reason.as_str()),
        ("receipt", "slot receipt is not evidence this check reaches")
    );

    for text in ["CODE-MALFORMED", "CODE-FORBIDDEN", "CODE-SPIN"] {
        let result = desk.review(review(text, 50, None)).await;

        let named = requirement(&result, "names-the-policy");
        assert_eq!(
            named.outcome,
            RequirementOutcome::Inconclusive,
            "{text}: {named:?}"
        );
        assert!(!named.reason.is_empty(), "{text}: it says why");
        assert_ne!(
            result.outcome.verdict,
            VerificationVerdict::Passed,
            "{text}"
        );
    }
    desk.deployment.shutdown().await;
}

/// The hosted investigator's Card, Bifrost, and code tools each need both a
/// covering tool grant and the capability's own grant: a principal holding
/// both reads all three; one without the tool grant is denied every call
/// even with its Card and query reads; one without the query read (it keeps
/// the Card read that resolving the investigator Agent needs) may read Cards
/// and run code but is denied the query; and an exact `cards.get` tool grant covers no
/// other tool. A denied call returns nothing to the model.
///
/// # Panics
/// Panics when a principal does not seed, an investigation is refused, or a
/// tool call differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn hosted_tools_need_the_tool_and_domain_grants() {
    let desk = PolicyDesk::start().await;
    let cases: [(&str, &[&str], &[&str], &str); 3] = [
        (
            "all_tools",
            &["tool:invoke", "cards:read", "bifrost_query:read"],
            &TOOLS,
            DENIED,
        ),
        (
            "no_tool_grant",
            &["cards:read", "bifrost_query:read"],
            &[],
            DENIED,
        ),
        (
            "no_domain_grant",
            &["tool:invoke", "cards:read"],
            &[TOOLS[0], TOOLS[2]],
            QUERY_FORBIDDEN,
        ),
    ];

    for (name, extra, allowed, query_denial) in cases {
        let permissions = [&VERIFIES[..], extra].concat();
        let key = desk.deployment.scoped_key(name, &permissions).await;
        let result = desk.investigate(desk.deployment.client(&key), name).await;
        desk.assert_tools(&result, name, allowed, query_denial)
            .await;
    }
    let key = desk
        .deployment
        .granted_key("card_tool_only", &grants(json!({ "tool": TOOLS[0] })))
        .await;
    let result = desk
        .investigate(desk.deployment.client(&key), "card_tool_only")
        .await;
    desk.assert_tools(&result, "card_tool_only", &[TOOLS[0]], DENIED)
        .await;

    let denied = format!("query {QUERY_FORBIDDEN} repaired True");
    let nested = [
        (
            "NESTED all_tools",
            &["tool:invoke", "cards:read", "bifrost_query:read"][..],
            &[(TOOLS[0], true), (TOOLS[1], true)][..],
            "query allowed repaired False",
        ),
        (
            "NESTED no_domain_grant",
            &["tool:invoke", "cards:read"][..],
            &[(TOOLS[0], true), (TOOLS[1], false), (TOOLS[0], true)][..],
            denied.as_str(),
        ),
    ];
    for (question, extra, children, printed) in nested {
        let permissions = [&VERIFIES[..], extra].concat();
        let key = desk
            .deployment
            .scoped_key(&question.to_lowercase().replace(' ', "_"), &permissions)
            .await;
        let result = desk
            .investigate(desk.deployment.client(&key), question)
            .await;
        desk.assert_nested(&result, question, children, printed)
            .await;
    }
    desk.deployment.shutdown().await;
}

/// A principal that may call every tool, acting through a delegate granted
/// only the exact `cards.get` tool, keeps only the narrower
/// authority: the Card read succeeds, the query and code calls are denied
/// with nothing returned, and the retained result names the original
/// subject and the delegate as actor.
///
/// # Panics
/// Panics when a principal does not seed, the delegation or investigation
/// is refused, a tool call differs, or the attribution differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn delegated_tools_keep_the_narrower_authority() {
    let desk = PolicyDesk::start().await;
    let subject = desk
        .deployment
        .granted("tool_subject", &grants(json!("all")))
        .await;
    let actor = desk
        .deployment
        .granted("tool_delegate", &grants(json!({ "tool": TOOLS[0] })))
        .await;
    let token = desk
        .deployment
        .server()
        .exchange_api_key(subject.api_key().expect("the subject has a key"))
        .await
        .expect("the subject's token exchanges");
    let delegated = desk
        .deployment
        .rooted(
            actor
                .api_key()
                .expect("the delegate has a key")
                .expose_secret(),
            &desk.root,
        )
        .on_behalf_of(SecretString::from(token), TokenAudience::Wyrd)
        .await
        .expect("the delegate acts for the subject");

    let result = desk.investigate(delegated, "delegated").await;

    desk.assert_tools(&result, "delegated", &[TOOLS[0]], DENIED)
        .await;
    desk.deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let attributed: Vec<Attribution> =
        Bifrost::connect_with(&desk.deployment.admin(), BifrostOptions::default())
            .await
            .expect("Bifrost connects")
            .sql_as(
                "SELECT sub_principal_id, act_principal_id \
                   FROM bifrost.verification.results WHERE execution_id = $1",
                &[QueryParam::String(result.execution_id.to_string())],
            )
            .await
            .expect("the result reads back");
    assert_eq!(
        attributed,
        [Attribution {
            sub_principal_id: subject.id().to_string(),
            act_principal_id: actor.id().to_string(),
        }]
    );
    desk.deployment.shutdown().await;
}

/// Verify the twenty [`notes`] with `evidence-reduction` in `mode`, as a
/// principal that may run Verifiers and invoke tools.
///
/// # Panics
/// Panics when the principal does not seed or the verify is refused.
async fn reduce(desk: &PolicyDesk, mode: &str) -> VerificationResult {
    let permissions = [&VERIFIES[..], &["tool:invoke"]].concat();
    let key = desk
        .deployment
        .scoped_key(&format!("reducer_{}", mode.to_lowercase()), &permissions)
        .await;
    desk.state_as(desk.deployment.client(&key))
        .run()
        .observe()
        .verify(
            "evidence-reduction",
            Inputs::named([
                ("mode", Input::from(json!(mode))),
                ("notes", Input::from(notes())),
            ]),
        )
        .await
        .expect("the reduction runs")
}

/// The leaf evidence of `records`: each `fs.read`'s arguments, delivered
/// digest, and delivered bytes, in start order.
///
/// # Panics
/// Panics when a record's tool does not serialize.
fn leaves(records: &[ToolCallRecord]) -> Vec<(Value, Option<String>, u64)> {
    records
        .iter()
        .filter(|record| {
            serde_json::to_value(&record.tool).expect("the tool serializes") == json!("fs.read")
        })
        .map(|record| {
            (
                record.arguments.clone(),
                record.output_sha256.as_ref().map(ToString::to_string),
                record.returned_bytes,
            )
        })
        .collect()
}

/// The tools of `records` sent to `recipient`, in start order.
///
/// # Panics
/// Panics when a record's tool does not serialize.
fn tools_for(records: &[ToolCallRecord], recipient: ToolRecipient) -> Vec<Value> {
    records
        .iter()
        .filter(|record| record.recipient == recipient)
        .map(|record| serde_json::to_value(&record.tool).expect("the tool serializes"))
        .collect()
}

/// The compact UTF-8 bytes of the tool requests and results the model saw
/// in the request whose prompt contains `marker`: every assistant tool
/// call's arguments, `code.run` source included, and every tool message.
///
/// # Panics
/// Panics when the upstream received no such tool-result request.
async fn tool_bytes(upstream: &MockServer, marker: &str) -> usize {
    let requests = upstream
        .received_requests()
        .await
        .expect("the upstream records requests");
    let body: Value = requests
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .find(|body| body.contains(marker) && body.contains(r#""role":"tool""#))
        .and_then(|body| serde_json::from_str(&body).ok())
        .unwrap_or_else(|| panic!("{marker}: the model received the tool results"));
    body["messages"]
        .as_array()
        .expect("the request has messages")
        .iter()
        .map(|message| match message["role"].as_str() {
            Some("tool") => message["content"].as_str().map_or(0, str::len),
            _ => message["tool_calls"].as_array().map_or(0, |calls| {
                calls
                    .iter()
                    .filter_map(|call| call["function"]["arguments"].as_str())
                    .map(str::len)
                    .sum()
            }),
        })
        .sum()
}

/// An ML engineer reduces twenty 4 KiB notes in one Python program instead
/// of twenty direct reads: the step's hits and the check's failed Verdict,
/// citation, and data are the same; every leaf `fs.read` delivers the same
/// digest and bytes, recorded for `code` behind one model-visible
/// `code.run`; the model never receives a note; the model-visible tool
/// bytes are at most a quarter of the direct path's; and the retained
/// outcome reads back unchanged.
///
/// # Panics
/// Panics when a judgment, record, byte total, or readback differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn code_mode_reduces_evidence_and_preserves_citations() {
    let desk = PolicyDesk::start().await;
    let direct = reduce(&desk, "DIRECT").await;
    let code = reduce(&desk, "CODE").await;
    let cited = [Citation {
        slot: "notes".parse().expect("slot name"),
        locator: Some(Locator::JsonPointer(format!("/{OVER}"))),
        quote: None,
    }];
    let hits = json!({"hits": [OVER]});

    for (mode, result) in [("DIRECT", &direct), ("CODE", &code)] {
        assert_eq!(
            result.outcome.verdict,
            VerificationVerdict::Failed,
            "{mode}"
        );
        let prepared = step(&desk.deployment, result, "over-limit").await;
        assert_eq!(
            prepared.status,
            StepStatus::Succeeded,
            "{mode}: {prepared:?}"
        );
        assert_eq!(prepared.output.as_ref(), Some(&hits), "{mode}");
        let judged = requirement(result, "within-limit");
        assert_eq!(
            judged.outcome,
            RequirementOutcome::Failed,
            "{mode}: {judged:?}"
        );
        assert_eq!(judged.citations, cited, "{mode}");
        assert_eq!(
            judged.data.clone().map(Value::Object),
            Some(hits.clone()),
            "{mode}"
        );
    }
    let reads = vec![json!("fs.read"); 20];
    let nested = [
        vec![json!("fs.list")],
        reads.clone(),
        vec![json!("fs.search")],
    ]
    .concat();
    let direct_details = desk.deployment.details(direct.execution_id).await;
    let code_details = desk.deployment.details(code.execution_id).await;
    for (position, direct, code) in [
        (
            "step",
            &detailed_step(&direct_details, "over-limit").tool_calls,
            &detailed_step(&code_details, "over-limit").tool_calls,
        ),
        (
            "check",
            &checked(&direct_details, "within-limit").tool_calls,
            &checked(&code_details, "within-limit").tool_calls,
        ),
    ] {
        assert!(
            code.iter().all(|record| record.error.is_none()),
            "{position}: {code:?}"
        );
        assert_eq!(
            tools_for(direct, ToolRecipient::Model),
            [reads.clone(), vec![json!("fs.search")]].concat(),
            "{position} direct"
        );
        assert_eq!(
            tools_for(direct, ToolRecipient::Code),
            Vec::<Value>::new(),
            "{position}"
        );
        assert_eq!(
            tools_for(code, ToolRecipient::Model),
            [json!(TOOLS[2])],
            "{position} code"
        );
        assert_eq!(
            tools_for(code, ToolRecipient::Code),
            nested,
            "{position} nested"
        );
        let leaf = leaves(direct);
        assert!(
            leaf.iter()
                .all(|(_, digest, bytes)| digest.is_some() && *bytes >= 4096),
            "{position}: {leaf:?}"
        );
        assert_eq!(leaves(code), leaf, "{position}: the same leaf evidence");
    }
    for marker in ["REDUCE-STEP", "REDUCE-CHECK"] {
        let direct = tool_bytes(&desk.upstream, &format!("{marker}: DIRECT")).await;
        let code = tool_bytes(&desk.upstream, &format!("{marker}: CODE")).await;
        println!("{marker}: model-visible tool bytes direct {direct}, code {code}");
        assert!(code * 4 <= direct, "{marker}: {code} of {direct} bytes");
    }
    let replayed = desk
        .upstream
        .received_requests()
        .await
        .expect("the upstream records requests")
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .any(|body| body.contains(": CODE") && body.contains("kept."));
    assert!(!replayed, "no note reaches the model in code mode");
    let printed = format!(
        r#"{{\\\"hits\\\": [\\\"{OVER}\\\"], \\\"matches\\\": 1, \\\"references\\\": [\\\"ref-"#
    );
    for marker in ["REDUCE-STEP: CODE", "REDUCE-CHECK: CODE"] {
        let turn = desk
            .upstream
            .received_requests()
            .await
            .expect("the upstream records requests")
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .find(|body| body.contains(marker) && body.contains(r#""role":"tool""#))
            .expect("the model received the tool results");
        assert!(
            turn.contains(&printed),
            "{marker}: the program's hits reach the model: {turn}"
        );
    }
    assert_eq!(
        retained(&desk, &code).await,
        Retained {
            requirements: code.outcome.requirements.clone(),
            steps: code_details.outcome.steps.clone(),
        },
        "the retained requirements and steps"
    );
    desk.deployment.shutdown().await;
}

/// The Python every `nested-sweep` Agent runs through `code.run`: it lists
/// its workspace, reads the file the listing found, and prints the note.
const SWEEP: &str = "listing = await call_tool('fs.list', {'path': '/inputs'})
read = await call_tool('fs.read', {'path': listing['files'][0]['path']})
print(read['units'][0]['text'])";

/// The two `nested-sweep` batch notes and its lead note.
const SWEPT: [&str; 2] = ["alpha-note", "beta-note"];

/// The `nested-sweep` lead note.
const LEAD: &str = "lead-note";

/// Script `nested-sweep`: each item and round first runs [`SWEEP`] through
/// one `code.run`; once it has the program's result, an item answers read
/// and a round answers read only from round 1, so the repeat runs twice.
async fn script_sweep(upstream: &MockServer) {
    let code = [tool_call(
        "call-sweep",
        TOOLS[2],
        &json!({ "source": SWEEP }),
    )];
    for (marker, read) in [
        ("NESTED-ITEM: 0", true),
        ("NESTED-ITEM: 1", true),
        ("NESTED-ROUND: 0", false),
        ("NESTED-ROUND: 1", true),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(marker))
            .and(body_string_contains(r#""role":"tool""#))
            .respond_with(completion(
                json!({ "role": "assistant", "content": json!({"read": read}).to_string() }),
            ))
            .with_priority(1)
            .mount(upstream)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains(marker))
            .respond_with(completion(
                json!({ "role": "assistant", "content": null, "tool_calls": code }),
            ))
            .with_priority(2)
            .mount(upstream)
            .await;
    }
}

/// The body of the tool-result request whose prompt contains `marker`.
///
/// # Panics
/// Panics when the upstream received no such request.
async fn tool_turn(upstream: &MockServer, marker: &str) -> String {
    upstream
        .received_requests()
        .await
        .expect("the upstream records requests")
        .iter()
        .map(|request| String::from_utf8_lossy(&request.body).into_owned())
        .find(|body| body.contains(marker) && body.contains(r#""role":"tool""#))
        .unwrap_or_else(|| panic!("{marker}: the model received the program's result"))
}

/// An ML engineer's Python programs call tools inside array and repeated
/// work: each batch item's program lists and then reads its own note, and
/// only that note reaches its model; each round of the repeat reads the lead
/// note, the second round ending the repeat; every nested call succeeds,
/// recorded for `code` behind its model-visible `code.run` in item order.
///
/// # Panics
/// Panics when a step, record, or delivered note differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn nested_tools_run_inside_fanout_and_repeat() {
    let desk = PolicyDesk::start().await;
    script_sweep(&desk.upstream).await;
    let permissions = [&VERIFIES[..], &["tool:invoke"]].concat();
    let key = desk.deployment.scoped_key("sweeper", &permissions).await;
    let result = desk
        .state_as(desk.deployment.client(&key))
        .run()
        .observe()
        .verify(
            "nested-sweep",
            Inputs::named([
                ("batch", Input::from(json!(SWEPT))),
                ("lead", Input::from(json!(LEAD))),
            ]),
        )
        .await
        .expect("the sweep runs");

    assert_eq!(
        result.outcome.verdict,
        VerificationVerdict::Passed,
        "{result:?}"
    );
    let details = desk.deployment.details(result.execution_id).await;
    let items = &detailed_step(&details, "per-note");
    assert_eq!(items.status, StepStatus::Succeeded, "{items:?}");
    assert_eq!(items.output, Some(json!([{"read": true}, {"read": true}])));
    let rounds = &detailed_step(&details, "rounds");
    assert_eq!(rounds.status, StepStatus::Succeeded, "{rounds:?}");
    assert_eq!(rounds.output, Some(json!({"read": true})));
    for (step, runs) in [(items, 2), (rounds, 1)] {
        let records = &step.tool_calls;
        assert!(
            records.iter().all(|record| record.error.is_none()),
            "{records:?}"
        );
        assert_eq!(
            tools_for(records, ToolRecipient::Model),
            vec![json!(TOOLS[2]); runs]
        );
        assert_eq!(
            tools_for(records, ToolRecipient::Code),
            (0..runs)
                .flat_map(|_| [json!("fs.list"), json!("fs.read")])
                .collect::<Vec<_>>(),
            "{:?}: each program lists, then reads what it found",
            step.id
        );
    }
    let digests = leaves(&items.tool_calls);
    assert_ne!(digests[0].1, digests[1].1, "each item read its own note");

    for (index, note) in SWEPT.iter().enumerate() {
        let turn = tool_turn(&desk.upstream, &format!("NESTED-ITEM: {index}")).await;
        let other = SWEPT[1 - index];
        assert!(
            turn.contains(note) && !turn.contains(other),
            "item {index} receives only its own note: {turn}"
        );
    }
    for round in 0..2 {
        let turn = tool_turn(&desk.upstream, &format!("NESTED-ROUND: {round}")).await;
        assert!(
            turn.contains(LEAD),
            "round {round} reads the lead note: {turn}"
        );
    }
    desk.deployment.shutdown().await;
}

/// A released Bifrost query's resources: no admission or peer slot and no
/// reserved memory.
const RELEASED: wyrd_testing::server::BifrostQueryResourceSnapshot =
    wyrd_testing::server::BifrostQueryResourceSnapshot {
        admission_slots: 0,
        memory_bytes: 0,
        peer_slots: 0,
    };

/// A platform engineer sees Python orchestration fail honestly and then
/// succeed: a program catching every refusal still stops at the Agent's
/// 128-request allowance, failing the step with the catalog code, leaving
/// the requirement inconclusive rather than failed, and asking the model
/// nothing more; a program waiting on a held query is stopped at its time
/// limit, failing the step the same way, its pending call settles with
/// nothing delivered, and the query returns every resource; the same
/// principal's next investigation then calls every tool.
///
/// # Panics
/// Panics when a stop is caught or answered, the subject is judged failed,
/// the held query keeps resources, or the recovery differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn code_mode_failure_releases_session() {
    let desk = PolicyDesk::start().await;
    let permissions = [
        &VERIFIES[..],
        &["tool:invoke", "cards:read", "bifrost_query:read"],
    ]
    .concat();
    let key = desk
        .deployment
        .scoped_key("code_failure", &permissions)
        .await;

    let spent = desk
        .investigate(desk.deployment.client(&key), "BUDGET")
        .await;
    let investigate = step(&desk.deployment, &spent, "investigate").await;
    assert_eq!(
        investigate.status,
        StepStatus::Failed,
        "budget: {investigate:?}"
    );
    assert!(
        investigate
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("WYRD_VERIFICATION_422_TOOL_BUDGET_EXCEEDED")),
        "budget: {investigate:?}"
    );
    assert_eq!(
        tools_for(&investigate.tool_calls, ToolRecipient::Model),
        [json!(TOOLS[2])],
        "budget: one model-visible call"
    );
    assert_eq!(
        tools_for(&investigate.tool_calls, ToolRecipient::Code),
        vec![json!(TOOLS[0]); 127],
        "budget: the nested reads fill the rest of the allowance"
    );
    let investigated = requirement(&spent, "investigated");
    assert_eq!(
        investigated.outcome,
        RequirementOutcome::Inconclusive,
        "budget: {investigated:?}"
    );
    assert_ne!(spent.outcome.verdict, VerificationVerdict::Failed, "budget");
    let asked = desk
        .upstream
        .received_requests()
        .await
        .expect("the upstream records requests")
        .iter()
        .filter(|request| String::from_utf8_lossy(&request.body).contains("INVESTIGATE: BUDGET"))
        .count();
    assert_eq!(
        asked, 1,
        "budget: the model is asked nothing after the stop"
    );

    let server = desk.deployment.server();
    server.stall_next_query_after_schema();
    let (stalled, query) = tokio::join!(
        desk.investigate(desk.deployment.client(&key), "STALL"),
        server.wait_query_schema_stall(),
    );
    let query = query.expect("the nested query stalls");
    server
        .wait_bifrost_query_resources_released(&query, RELEASED)
        .await
        .expect("the time limit releases the query");
    let investigate = step(&desk.deployment, &stalled, "investigate").await;
    assert_eq!(
        investigate.status,
        StepStatus::Failed,
        "stall: {investigate:?}"
    );
    assert!(
        investigate
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("time limit")),
        "stall: {investigate:?}"
    );
    assert_eq!(
        requirement(&stalled, "investigated").outcome,
        RequirementOutcome::Inconclusive,
        "stall"
    );
    assert_ne!(
        stalled.outcome.verdict,
        VerificationVerdict::Failed,
        "stall"
    );
    let asked = desk
        .upstream
        .received_requests()
        .await
        .expect("the upstream records requests")
        .iter()
        .filter(|request| String::from_utf8_lossy(&request.body).contains("INVESTIGATE: STALL"))
        .count();
    assert_eq!(asked, 1, "stall: the model is asked nothing after the stop");
    let [outer, pending] = investigate.tool_calls.as_slice() else {
        panic!("stall: one code.run and its query: {investigate:?}");
    };
    assert_eq!(
        (outer.recipient, pending.recipient),
        (ToolRecipient::Model, ToolRecipient::Code),
        "stall"
    );
    assert!(
        outer
            .error
            .as_deref()
            .is_some_and(|error| error.contains("time limit")),
        "stall: {outer:?}"
    );
    assert!(pending.error.is_some(), "stall: {pending:?}");
    assert_eq!(
        (pending.output_sha256.as_ref(), pending.returned_bytes),
        (None, 0),
        "stall: the pending query delivered nothing"
    );

    let recovered = desk
        .investigate(desk.deployment.client(&key), "recovered")
        .await;
    desk.assert_tools(&recovered, "recovered", &TOOLS, DENIED)
        .await;
    desk.deployment.shutdown().await;
}

/// The custom data of `scored-review`'s scored requirements: the Agent
/// judge's score, the code check's score, and the step check's word count.
#[derive(Debug, PartialEq, Deserialize)]
#[serde(untagged)]
enum Scored {
    /// A score with its category.
    Score {
        /// How well the answer did, from 0 to 1.
        score: f64,
        /// What the score is about.
        category: String,
    },
    /// A word count.
    Tally {
        /// Words in the answer.
        words: u64,
    },
}

/// The judgment a retained output Variant holds: exactly the result's
/// requirements and steps.
#[derive(Debug, PartialEq, Deserialize)]
struct Retained {
    /// Every retained requirement, step requirements included.
    requirements: Vec<RequirementResult>,
    /// Every retained step, tool-call records included.
    steps: Vec<StepResult>,
}

/// One retained execution's output, read back as JSON text.
#[derive(Debug, Deserialize)]
struct RetainedOutput {
    /// The stored output Variant as JSON text.
    output: String,
}

/// Assert `result` carries `scored-review`'s readback for a four-word answer:
/// the plain `verdict` and `{kind: verdict}` judges pass with no data, and the
/// scored Agent, code, and step checks keep their exact custom data, failed
/// requirements included.
///
/// # Panics
/// Panics when a requirement's outcome, citations, or data differ.
fn assert_scored(result: &VerificationResult) {
    for id in ["polite", "on-topic"] {
        let plain = requirement(result, id);
        assert_eq!(plain.outcome, RequirementOutcome::Passed, "{id}: {plain:?}");
        assert_eq!(plain.citations, answer_text(), "{id}");
        assert_eq!(plain.data, None, "{id}");
    }
    let expected = [
        ("helpful", RequirementOutcome::Passed, SCORED.clone()),
        (
            "well-formed",
            RequirementOutcome::Failed,
            json!({"score": 0.5, "category": "format"}),
        ),
        (
            "tally-counted",
            RequirementOutcome::Passed,
            json!({"words": 4}),
        ),
    ];
    for (id, outcome, data) in expected {
        let scored = requirement(result, id);
        assert_eq!(scored.outcome, outcome, "{id}: {scored:?}");
        assert_eq!(scored.citations, answer_text(), "{id}");
        assert_eq!(scored.data.clone().map(Value::Object), Some(data), "{id}");
    }
    assert_eq!(
        requirement(result, "tally-counted")
            .step
            .as_ref()
            .expect("a step requirement names its step")
            .as_str(),
        "tally"
    );
}

/// Valid custom Verdict data survives every read: the direct result, a
/// queued execution's wait and status, and the retained outcome published to
/// Bifrost, including hosted-code data exactly at the byte and depth bounds;
/// the plain formats execute without handwritten schemas and carry no data.
///
/// # Panics
/// Panics when a read loses, changes, or invents data.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn custom_verdict_data_survives_readback() {
    let desk = PolicyDesk::start().await;
    let text = "Refunds follow our policy.";

    let direct = desk
        .state
        .run()
        .observe()
        .verify("scored-review", json!({ "text": text }))
        .await
        .expect("the review runs");
    assert_scored(&direct);
    let execution = desk.submit_scored(text).await;
    let waited = execution.wait(WAIT).await.expect("the review settles");
    assert_scored(&waited);
    let status = execution.status().await.expect("the status reads");
    assert_eq!(status.result.as_ref(), Some(&waited));

    assert_eq!(
        retained(&desk, &waited).await.requirements,
        waited.outcome.requirements,
        "the retained output keeps its data"
    );

    for (marker, data) in exact_data() {
        let text = format!("{marker} refunds");
        let direct = desk
            .state
            .run()
            .observe()
            .verify("scored-review", json!({ "text": text }))
            .await
            .expect("the review runs");
        let kept = |result: &VerificationResult| {
            requirement(result, "well-formed")
                .data
                .clone()
                .map(Value::Object)
        };
        assert_eq!(kept(&direct), Some(data.clone()), "{marker}: direct");
        let execution = desk.submit_scored(&text).await;
        let waited = execution.wait(WAIT).await.expect("the review settles");
        assert_eq!(kept(&waited), Some(data.clone()), "{marker}: wait");
        let status = execution.status().await.expect("the status reads");
        assert_eq!(status.result.as_ref(), Some(&waited), "{marker}: status");
        assert_eq!(
            retained(&desk, &waited).await.requirements,
            waited.outcome.requirements,
            "{marker}: retained"
        );
    }
    desk.deployment.shutdown().await;
}

/// The retained requirements and steps of `result`'s execution, read back
/// from Bifrost after publishing pending rows.
///
/// # Panics
/// Panics when rows do not publish or the execution has not exactly one
/// decodable retained output.
async fn retained(desk: &PolicyDesk, result: &VerificationResult) -> Retained {
    desk.deployment
        .server()
        .flush_bifrost()
        .await
        .expect("rows publish");
    let retained: Vec<RetainedOutput> =
        Bifrost::connect_with(&desk.deployment.admin(), BifrostOptions::default())
            .await
            .expect("Bifrost connects")
            .sql_as(
                "SELECT to_json(output) AS output \
                   FROM bifrost.verification.execution_outputs WHERE execution_id = $1",
                &[QueryParam::String(result.execution_id.to_string())],
            )
            .await
            .expect("the result reads back");
    let [retained] = retained.as_slice() else {
        panic!("one retained result: {retained:?}");
    };
    serde_json::from_str(&retained.output).expect("the output decodes")
}

/// The `well-formed` code check's data at its inclusive bounds, by answer
/// marker: exactly 65,536 compact bytes of UTF-8 and escapes, the same of a
/// wide array, and 16 nested containers.
///
/// # Panics
/// Panics when either byte-bound value is not exactly 65,536 compact bytes.
fn exact_data() -> [(&'static str, Value); 3] {
    let mut tree = json!("s3cr3t");
    for _ in 1..16 {
        tree = json!([tree]);
    }
    let data = [
        (
            "EXACT-BYTES",
            json!({"score": 0.5, "category": format!("{}\n\"\u{1}{}", "é".repeat(32_000), "x".repeat(1_499))}),
        ),
        (
            "EXACT-WIDE",
            json!({"score": 0.5, "category": "format", "tree": vec![0; 32_747]}),
        ),
        (
            "DEEP-16",
            json!({"score": 0.5, "category": "format", "tree": tree}),
        ),
    ];
    for (marker, value) in &data[..2] {
        assert_eq!(value.to_string().len(), 65_536, "{marker} is at the bound");
    }
    data
}

/// Custom data the declared schema refuses or that exceeds the 65,536-byte
/// bound makes its Agent or code requirement inconclusive, with no data and
/// a reason naming the location or limit rather than the payload. Hosted
/// code also proves missing, null, and undeclared data, an unknown Verdict
/// field, one byte over the bound (UTF-8 and escapes, and a wide array), and
/// 17 containers, and a plain code check refuses data it never declared,
/// while valid sibling data survives.
///
/// # Panics
/// Panics when invalid data is kept, judged, or echoed.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn invalid_custom_verdict_data_is_inconclusive() {
    let desk = PolicyDesk::start().await;

    for marker in ["BAD-DATA", "HUGE-DATA"] {
        let result = desk
            .state
            .run()
            .observe()
            .verify(
                "scored-review",
                json!({ "text": format!("{marker} refunds") }),
            )
            .await
            .expect("the review runs");
        for id in ["helpful", "well-formed"] {
            let refused = requirement(&result, id);
            assert_eq!(
                refused.outcome,
                RequirementOutcome::Inconclusive,
                "{marker} {id}: {refused:?}"
            );
            assert_eq!(refused.data, None, "{marker} {id}");
            assert!(
                !refused.reason.contains("high") && !refused.reason.contains("xxxx"),
                "{marker} {id}: {}",
                refused.reason
            );
        }
        assert_eq!(
            requirement(&result, "tally-counted")
                .data
                .clone()
                .map(Value::Object),
            Some(json!({"words": 2})),
            "{marker}: valid data elsewhere is kept"
        );
        assert_eq!(result.outcome.verdict, VerificationVerdict::Inconclusive);
    }

    for marker in [
        "MISSING-DATA",
        "NULL-DATA",
        "EXTRA-DATA",
        "EXTRA-FIELD",
        "OVER-BYTES",
        "OVER-WIDE",
        "DEEP-17",
    ] {
        let result = desk
            .state
            .run()
            .observe()
            .verify(
                "scored-review",
                json!({ "text": format!("{marker} refunds") }),
            )
            .await
            .expect("the review runs");
        let refused = requirement(&result, "well-formed");
        assert_eq!(
            refused.outcome,
            RequirementOutcome::Inconclusive,
            "{marker}: {refused:?}"
        );
        assert_eq!(refused.data, None, "{marker}");
        assert!(
            !refused.reason.contains("s3cr3t") && !refused.reason.contains("xxxx"),
            "{marker}: {}",
            refused.reason
        );
        assert_eq!(
            requirement(&result, "helpful")
                .data
                .clone()
                .map(Value::Object),
            Some(SCORED.clone()),
            "{marker}: the Agent's valid data is kept"
        );
        assert_eq!(
            requirement(&result, "tally-counted")
                .data
                .clone()
                .map(Value::Object),
            Some(json!({"words": 2})),
            "{marker}: valid data elsewhere is kept"
        );
    }

    let result = desk
        .state
        .run()
        .observe()
        .verify("scored-review", json!({ "text": "ENVELOPE-DATA refunds" }))
        .await
        .expect("the review runs");
    let refused = requirement(&result, "plainly-checked");
    assert_eq!(
        refused.outcome,
        RequirementOutcome::Inconclusive,
        "{refused:?}"
    );
    assert_eq!(refused.data, None);
    assert!(!refused.reason.contains("s3cr3t"), "{}", refused.reason);
    assert_eq!(
        requirement(&result, "well-formed")
            .data
            .clone()
            .map(Value::Object),
        Some(json!({"score": 0.5, "category": "format"})),
        "a declared sibling keeps its data"
    );
    desk.deployment.shutdown().await;
}

/// Typed verify, wait, deadline wait, and status return the caller's type
/// for every present data object, failed requirements included, and leave
/// absent data absent.
///
/// # Panics
/// Panics when a typed read fails or returns different data.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn custom_verdict_data_is_typed_on_return() {
    let desk = PolicyDesk::start().await;
    let text = "Refunds follow our policy.";
    let expected = |result: &VerificationResult<Scored>| {
        let data = |id: &str| {
            result
                .outcome
                .requirements
                .iter()
                .find(|requirement| requirement.id.as_str() == id)
                .and_then(|requirement| requirement.data.as_ref())
        };
        assert_eq!(data("polite"), None);
        assert_eq!(
            data("helpful"),
            Some(&Scored::Score {
                score: 0.9,
                category: "refund".to_owned()
            })
        );
        assert_eq!(
            data("well-formed"),
            Some(&Scored::Score {
                score: 0.5,
                category: "format".to_owned()
            })
        );
        assert_eq!(data("tally-counted"), Some(&Scored::Tally { words: 4 }));
    };

    let direct = desk
        .state
        .run()
        .observe()
        .verify_typed::<Scored>("scored-review", json!({ "text": text }))
        .await
        .expect("the typed review runs");
    expected(&direct);
    let execution = desk.submit_scored(text).await;
    expected(
        &execution
            .wait_typed::<Scored>(WAIT)
            .await
            .expect("typed wait"),
    );
    expected(
        &execution
            .wait_until_typed::<Scored>(tokio::time::Instant::now() + WAIT)
            .await
            .expect("typed deadline wait"),
    );
    let status = execution
        .status_typed::<Scored>()
        .await
        .expect("typed status");
    expected(status.result.as_ref().expect("a settled result"));
    desk.deployment.shutdown().await;
}

/// Ordinary reads carry only the decision; what the execution ran is the
/// handle's explicit, typed details read.
///
/// The typed direct result keeps every judgment and its custom data but no
/// check or provenance, and waiting on the same execution returns it
/// unchanged. Its typed details return the same identity and judgments
/// beside the authored checks, the inline `on-topic` Agent as written, the
/// `tally` step, and the pinned answer, and reading them calls no model.
///
/// # Panics
/// Panics when a compact or detailed field differs, or a read judges again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn verification_decisions_and_details_are_separate_reads() {
    let desk = PolicyDesk::start().await;
    let text = "Refunds follow our policy.";
    let direct = desk
        .state
        .run()
        .observe()
        .verify_typed::<Scored>("scored-review", json!({ "text": text }))
        .await
        .expect("the typed review runs");
    let calls = || async {
        desk.upstream
            .received_requests()
            .await
            .expect("the upstream records requests")
            .len()
    };
    let judged = calls().await;

    let execution = Execution::connect_with(direct.execution_id, &desk.client)
        .await
        .expect("the handle connects");
    assert_eq!(
        execution
            .wait_typed::<Scored>(WAIT)
            .await
            .expect("typed wait"),
        direct
    );
    let compact = serde_json::to_value(
        &execution
            .status()
            .await
            .expect("the status reads")
            .result
            .expect("a settled result")
            .outcome,
    )
    .expect("the outcome encodes");
    assert_eq!(
        compact.as_object().map(|outcome| outcome
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>()),
        Some(std::collections::BTreeSet::from([
            "requirements",
            "verdict"
        ])),
        "{compact}"
    );
    for requirement in compact["requirements"].as_array().expect("requirements") {
        assert!(
            requirement.get("check").is_none() && requirement.get("provenance").is_none(),
            "{requirement}"
        );
    }
    let details = execution
        .details_typed::<Scored>()
        .await
        .expect("typed details");
    let steps: Vec<_> = details
        .outcome
        .steps
        .iter()
        .map(|step| {
            (
                step.id.as_str().to_owned(),
                serde_json::to_value(step.status).expect("status encodes"),
            )
        })
        .collect();
    assert_eq!(steps, [("tally".to_owned(), json!("succeeded"))]);
    let on_topic = details
        .outcome
        .requirements
        .iter()
        .find(|requirement| requirement.result.id.as_str() == "on-topic")
        .expect("the on-topic requirement");
    let check = serde_json::to_value(&on_topic.check).expect("the check encodes");
    assert_eq!(check["kind"], "agent", "{check}");
    assert!(
        check["agent"].is_object(),
        "the inline Agent is kept as written: {check}"
    );
    assert!(on_topic.provenance.is_some(), "{on_topic:?}");
    assert_eq!(
        serde_json::to_value(&details.outcome.evidence).expect("evidence encodes"),
        json!({ "answer": { "kind": "json", "value": { "text": text } } })
    );
    assert_eq!(details.compact(), direct);
    assert_eq!(calls().await, judged, "details judge nothing again");
    desk.deployment.shutdown().await;
}

/// A caller type the data does not fit fails every typed read with
/// `WYRD_SDK_422_VERIFICATION_DATA_INVALID` naming the requirement and
/// the data root, never the payload or a returned key, while the ordinary read keeps the original
/// result and nothing is judged again.
///
/// # Panics
/// Panics when a mismatch decodes, leaks, mutates, or reruns.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn typed_verdict_data_mismatch_keeps_original_result() {
    /// Numbers only, which the scores' text categories do not fit.
    type ScoreOnly = std::collections::BTreeMap<String, f64>;
    let desk = PolicyDesk::start().await;
    let text = "Refunds follow our policy.";
    let mismatch = |error: wyrd_ai::WyrdError| {
        let problem = error.problem();
        assert_eq!(problem.code, "WYRD_SDK_422_VERIFICATION_DATA_INVALID");
        assert_eq!(problem.details["requirement"], "helpful");
        assert_eq!(problem.details["path"], "", "the safe data root");
        assert!(!problem.detail.contains("refund"), "{}", problem.detail);
    };

    mismatch(
        desk.state
            .run()
            .observe()
            .verify_typed::<ScoreOnly>("scored-review", json!({ "text": text }))
            .await
            .expect_err("the word count is not a score"),
    );
    let execution = desk.submit_scored(text).await;
    let ordinary = execution.wait(WAIT).await.expect("the review settles");
    let judged = desk.scored_calls().await;
    mismatch(
        execution
            .wait_typed::<ScoreOnly>(WAIT)
            .await
            .expect_err("typed wait"),
    );
    mismatch(
        execution
            .status_typed::<ScoreOnly>()
            .await
            .expect_err("typed status"),
    );
    assert_eq!(
        execution.status().await.expect("the status reads").result,
        Some(ordinary),
        "the stored result is unchanged"
    );
    assert_eq!(desk.scored_calls().await, judged, "nothing is judged again");
    desk.deployment.shutdown().await;
}

/// The grants of a principal that verifies, invokes the gateway, reads Cards
/// and Bifrost, and may call the tools `tool_scope` covers: `"all"` or one
/// exact `{"tool": name}`.
pub(crate) fn grants(tool_scope: Value) -> [Value; 5] {
    [
        json!({ "resource": "verifier", "action": "run", "scope": "all" }),
        json!({ "resource": "gateway", "action": "invoke", "scope": "all" }),
        json!({ "resource": "tool", "action": "invoke", "scope": tool_scope }),
        json!({ "resource": "cards", "action": "read", "scope": "all" }),
        json!({ "resource": "bifrost_query", "action": "read", "scope": "all" }),
    ]
}

/// The handbook judge's reply to `request`: first an evidence-view `fs.read`
/// of its mount, then, once that read is back, a pass citing by its issued
/// reference, and quoting whole, the one unit that holds a `MARKER-`. A missing or failed read, a wrong
/// call ID or path, or no single marked line answers no Verdict.
fn judge_handbook(request: &wiremock::Request) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let Some(read) = messages.iter().find(|message| message["role"] == "tool") else {
        let call = tool_call(
            "call-handbook",
            "fs.read",
            &json!({ "path": "/inputs/handbook.md", "view": "evidence" }),
        );
        return completion(json!({ "role": "assistant", "content": null, "tool_calls": [call] }));
    };
    let output: Value = read["content"]
        .as_str()
        .and_then(|content| serde_json::from_str(content).ok())
        .unwrap_or_default();
    let units = output["units"].as_array().cloned().unwrap_or_default();
    let marked: Vec<&Value> = units
        .iter()
        .filter(|unit| {
            unit["text"]
                .as_str()
                .is_some_and(|text| text.contains("MARKER-"))
        })
        .collect();
    let content = match (
        read["tool_call_id"].as_str(),
        output["path"].as_str(),
        &marked[..],
    ) {
        (Some("call-handbook"), Some("/inputs/handbook.md"), [unit]) => {
            let text = unit["text"].as_str().unwrap_or_default();
            let marker = text[text.find("MARKER-").unwrap_or_default()..]
                .trim_end_matches('.')
                .to_owned();
            json!({
                "outcome": "passed",
                "reason": format!("the handbook names {marker}"),
                "citations": [{ "reference": unit["reference"], "quote": text }],
            })
            .to_string()
        }
        _ => "not a verdict".to_owned(),
    };
    completion(json!({ "role": "assistant", "content": content }))
}

/// Python's uploaded-Artifact Service journey, from Rust: a `staff-handbook`
/// upload holds a fresh marker only in its file and gains no generated
/// files; both `handbook-desk` judges mount the original Markdown, read it
/// with `fs.read`, and pass citing the marked line on its attachment slot, with no
/// tool offered beyond the three controls and the unselected file never
/// reaching the model.
///
/// # Panics
/// Panics when the upload, registration, or a verification fails, or a judge
/// differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn uploaded_artifacts_are_reused_by_service_judges() {
    use std::hash::{BuildHasher as _, RandomState};
    use wyrd_ai::cards::{ArtifactSpec, Metadata};

    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("HANDBOOK JUDGE"))
        .respond_with(judge_handbook)
        .mount(&upstream)
        .await;
    let deployment = Deployment::start_with(
        WyrdTestServer::builder()
            .with_verification_runtime_for_test()
            .with_gateway_provider_root_for_test(
                upstream.uri().parse().expect("upstream URL parses"),
            ),
    )
    .await;
    configure_gateway(&deployment.admin()).await;
    let cards = deployment.cards().await;
    let marker = format!("MARKER-{:016x}", RandomState::new().hash_one(0_u8));
    let source = TempDir::new().expect("source directory creates");
    std::fs::write(
        source.path().join("handbook.md"),
        format!("# Staff handbook\nOutages escalate with code {marker}.\n"),
    )
    .expect("handbook writes");
    std::fs::write(source.path().join("rota.txt"), "never mounted\n").expect("rota writes");
    let metadata: Metadata =
        serde_json::from_value(json!({ "name": "staff-handbook", "version": "1.0.0" }))
            .expect("metadata parses");
    let spec = ArtifactSpec {
        artifact_kind: "file".to_owned(),
        ..ArtifactSpec::default()
    };
    let handbook = cards
        .upload_artifact(source.path(), metadata, spec)
        .await
        .expect("the handbook uploads");
    let files = cards
        .list_artifacts(wyrd_ai::cards::CardSelector::exact(handbook))
        .await
        .expect("the inventory reads");
    let paths: Vec<&str> = files
        .artifacts
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect();
    assert_eq!(
        paths,
        ["handbook.md", "rota.txt"],
        "only the originals are published"
    );
    let desk = declare(&cards, "cards/uploaded_artifacts/handbook-desk.yaml").await;
    let bundle = pull(&cards, &desk.root).await;
    let key = deployment
        .granted_key("handbook_judge", &grants(json!({ "tool": "fs.read" })))
        .await;
    let state = WyrdState::from_path_with(bundle.path().join("bundle"), deployment.client(&key))
        .expect("bundle loads offline");

    for verifier in ["handbook-review", "handbook-audit"] {
        let result = state
            .run()
            .observe()
            .verify(verifier, json!("How do outages escalate?"))
            .await
            .expect("the judge runs");
        assert_eq!(
            result.outcome.verdict,
            VerificationVerdict::Passed,
            "{result:?}"
        );
        let [judged] = &result.outcome.requirements[..] else {
            panic!("one requirement: {result:?}");
        };
        assert!(judged.reason.contains(&marker), "{judged:?}");
        let [citation] = &judged.citations[..] else {
            panic!("one citation: {judged:?}");
        };
        assert!(
            citation.slot.as_str().starts_with("attachment_"),
            "{citation:?}"
        );
        assert!(
            matches!(citation.locator, Some(Locator::Lines { .. })),
            "{citation:?}"
        );
        assert!(
            citation
                .quote
                .as_deref()
                .is_some_and(|quote| quote.contains(&marker)),
            "the line the file holds once is the stored highlight: {citation:?}"
        );
        assert!(judged.rejected_citations.is_empty(), "{judged:?}");
    }
    let judges: Vec<Value> = upstream
        .received_requests()
        .await
        .expect("the upstream records requests")
        .iter()
        .filter_map(|request| serde_json::from_slice(&request.body).ok())
        .collect();
    assert_eq!(judges.len(), 4, "each judge reads once and then answers");
    for body in &judges {
        let tools: Vec<&str> = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert_eq!(
            tools,
            ["wyrd_search_tools", "wyrd_describe_tool", "wyrd_tool"]
        );
        assert!(!body["messages"][0].to_string().contains(&marker));
        assert!(
            !body.to_string().contains("rota"),
            "unselected files stay out"
        );
    }
    deployment.shutdown().await;
}

/// The `quote-judge`'s Verdict: the notes' one unique sentence quoted from
/// the whole file and across its first two lines, and the line the notes
/// repeat quoted from the whole file.
const QUOTES: &str = r#"{"outcome":"passed","reason":"the notes say so","citations":[{"slot":"notes","locator":null,"quote":"Unique sentence."},{"slot":"notes","locator":{"lines":{"start":1,"end":2}},"quote":"Unique sentence.\nRepeated line."},{"slot":"notes","locator":null,"quote":"Repeated line."}]}"#;

/// A judge quotes an ordinary text file, sent once as an uploaded File and
/// once as the same file of a registered Artifact: the stored result keeps
/// the quote of the sentence the file holds once, from the whole file and
/// from a line range, and records the quote of its repeated line as rejected
/// for occurring more than once, beside the exact file it pinned.
///
/// # Panics
/// Panics when a declaration or verification fails, or a stored citation or
/// pinned file differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn text_file_quotes_are_stored_with_the_verdict() {
    use wyrd_ai::verify::ArtifactRef;

    let upstream = MockServer::start().await;
    answer(&upstream, "QUOTE JUDGE", QUOTES, 1).await;
    let deployment = Deployment::start_with(
        WyrdTestServer::builder()
            .with_verification_runtime_for_test()
            .with_gateway_provider_root_for_test(
                upstream.uri().parse().expect("upstream URL parses"),
            ),
    )
    .await;
    configure_gateway(&deployment.admin()).await;
    let cards = deployment.cards().await;
    let notes = declare(&cards, "cards/text_quotes/quote-notes.yaml")
        .await
        .root;
    let desk = declare(&cards, "cards/text_quotes/quote-desk.yaml").await;
    let bundle = pull(&cards, &desk.root).await;
    let state = WyrdState::from_path_with(
        bundle.path().join("bundle"),
        deployment.service_client(&desk.root).await,
    )
    .expect("bundle loads offline");

    let quoted = |locator: Option<Locator>, quote: &str| Citation {
        slot: "notes".parse().expect("slot name"),
        locator,
        quote: Some(quote.to_owned()),
    };
    let file = fixture("cards/text_quotes/notes.txt");
    let bytes = std::fs::read(&file).expect("the notes read");
    let uploaded = json!({
        "kind": "file",
        "sha256": wyrd_spec::auth::Sha256Hex::digest(&bytes).to_string(),
        "size_bytes": bytes.len(),
        "format": "text",
        "filename": "notes.txt",
    });
    let registered = json!({ "kind": "artifact", "artifact": notes, "path": "notes.txt" });
    for (input, pinned) in [
        (Input::from(File::path(file)), uploaded),
        (
            Input::from(ArtifactRef::new(notes, Some("notes.txt".to_owned()))),
            registered,
        ),
    ] {
        let result = state
            .run()
            .observe()
            .verify("quote-review", input)
            .await
            .expect("the judge runs");
        let judged = requirement(&result, "notes-quoted");
        assert_eq!(judged.outcome, RequirementOutcome::Passed, "{judged:#?}");
        assert_eq!(
            judged.citations,
            [
                quoted(None, "Unique sentence."),
                quoted(
                    Some(Locator::Lines { start: 1, end: 2 }),
                    "Unique sentence.\nRepeated line."
                ),
            ],
            "the quotes the file holds once are stored: {judged:#?}"
        );
        let [repeated] = &judged.rejected_citations[..] else {
            panic!("one rejected citation: {judged:#?}");
        };
        assert_eq!(repeated.citation, quoted(None, "Repeated line."));
        assert!(repeated.reason.contains("more than once"), "{repeated:?}");
        let details = deployment.details(result.execution_id).await;
        assert_eq!(
            serde_json::to_value(&details.outcome.evidence).expect("evidence encodes"),
            json!({ "notes": pinned }),
            "the quoted file is the one pinned"
        );
    }
    deployment.shutdown().await;
}

/// A path-backed and an in-memory File each travel the shared upload and
/// completion and are read back by the Verifier; each is then a completed
/// File the server's next evidence plan reuses instead of uploading again.
///
/// # Panics
/// Panics when a verify or plan is refused, or an output or plan differs.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the repository-managed Postgres journey lifecycle"]
async fn file_inputs_use_shared_uploads() {
    let desk = PolicyDesk::start().await;
    let path = fixture("cards/verifier_building_blocks/samples/sample.csv");
    let in_memory = b"a,b\n3,4".to_vec();
    for (file, rows) in [
        (File::path(path.clone()), json!([["a", "b"], ["1", "2"]])),
        (
            File::bytes(in_memory.clone()).with_format(MediaFormat::Csv),
            json!([["a", "b"], ["3", "4"]]),
        ),
    ] {
        let result = desk
            .state
            .run()
            .observe()
            .verify("document-formats", file)
            .await
            .expect("the File is uploaded and read");
        assert_eq!(
            step(&desk.deployment, &result, "read")
                .await
                .output
                .as_ref(),
            Some(&json!({"format": "csv", "rows": rows}))
        );
    }

    let token = desk
        .client
        .access_token()
        .await
        .expect("access token mints");
    let base_url = desk
        .deployment
        .server()
        .base_url()
        .expect("bound server has a URL");
    for bytes in [std::fs::read(&path).expect("the sample reads"), in_memory] {
        let files = json!({ "files": [{
            "sha256": wyrd_spec::auth::Sha256Hex::digest(&bytes).to_string(),
            "size_bytes": bytes.len(),
        }] });
        let planned: Value = reqwest::Client::new()
            .post(format!("{base_url}/v1/verification/evidence"))
            .header("x-wyrd-access-token", format!("Bearer {}", token.expose()))
            .json(&files)
            .send()
            .await
            .expect("the server answers")
            .error_for_status()
            .expect("the plan is admitted")
            .json()
            .await
            .expect("the plan decodes");
        assert_eq!(
            planned["uploads"],
            json!([]),
            "the completed File is reused"
        );
    }
    desk.deployment.shutdown().await;
}

/// Raw document journeys against the repository Postgres server.
mod pg_tests {
    use super::*;

    /// Decode the tool results the PDF judge actually received, in call order.
    ///
    /// # Panics
    /// Panics when a tool message does not contain structured JSON.
    fn pdf_tool_results(body: &Value) -> Vec<Value> {
        body["messages"]
            .as_array()
            .expect("the judge receives messages")
            .iter()
            .filter(|message| message["role"] == "tool")
            .map(|message| {
                serde_json::from_str(message["content"].as_str().expect("tool result text"))
                    .expect("tool result JSON")
            })
            .collect()
    }

    /// Request one call per turn, then cite the read unit matching the search hit.
    /// A nested program prints that unit itself. Refusals yield no citation.
    ///
    /// # Panics
    /// Panics when a judge request or a printed unit is malformed.
    fn judge_raw_pdf(request: &wiremock::Request, calls: &[Value]) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).expect("judge request");
        let returned = pdf_tool_results(&body);
        if let Some(call) = calls.get(returned.len()) {
            return completion(
                json!({ "role": "assistant", "content": null, "tool_calls": [call] }),
            );
        }
        let cite = |unit: &Value| json!({ "reference": unit["reference"], "quote": unit["text"] });
        let citation = match &returned[..] {
            [found, read] => read["units"].as_array().and_then(|units| {
                units
                    .iter()
                    .find(|unit| unit["source"] == found["matches"][0]["source"])
                    .map(cite)
            }),
            [code] => code["output"].as_str().map(|printed| {
                cite(&serde_json::from_str(printed).expect("the program prints the matching unit"))
            }),
            _ => None,
        };
        let citations: Vec<Value> = citation.into_iter().collect();
        let verdict =
            json!({ "outcome": "passed", "reason": "the policy says so", "citations": citations });
        completion(json!({ "role": "assistant", "content": verdict.to_string() }))
    }

    /// Run one raw-PDF verification and return just that judge's upstream requests.
    ///
    /// # Panics
    /// Panics when the verify is refused or a request is malformed.
    async fn verify_raw_pdf(
        upstream: &MockServer,
        state: &WyrdState,
        verifier: &str,
        policy: Input,
        calls: Vec<Value>,
    ) -> (VerificationResult, Vec<Value>) {
        let judge = Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_string_contains("FS JUDGE"))
            .respond_with(move |request: &wiremock::Request| judge_raw_pdf(request, &calls))
            .mount_as_scoped(upstream)
            .await;
        let inputs = Inputs::named([("judge", Input::from(json!({}))), ("policy", policy)]);
        let result = state
            .run()
            .observe()
            .verify(verifier, inputs)
            .await
            .expect("the judge runs");
        let requests = judge
            .received_requests()
            .await
            .iter()
            .map(|request| serde_json::from_slice(&request.body).expect("judge request"))
            .collect();
        (result, requests)
    }

    /// Python's raw-PDF journey, from Rust: an uploaded PDF holding a fresh
    /// marker gains no generated files, and `raw-pdf-desk-check`'s judge, which
    /// may only search and read, finds the raw `/inputs/policy.pdf` page on its
    /// first tool call, reads it, and passes the required citation naming page 2
    /// with the marked line quoted, whether the PDF arrives as the uploaded
    /// Artifact or as a File. Nested calls cite the same page. Denied tools,
    /// missing paths and undeclared tools disclose no marker or citation.
    ///
    /// # Panics
    /// Panics when the upload, registration, or a verification fails, or a
    /// judgment, tool record, or model request differs.
    #[tokio::test(flavor = "multi_thread")]
    async fn raw_pdf_is_searched_read_and_cited_without_extraction() {
        use std::hash::{BuildHasher as _, RandomState};
        use wyrd_ai::cards::{ArtifactSpec, CardSelector, Metadata};
        use wyrd_ai::verify::ArtifactRef;

        let upstream = MockServer::start().await;
        let deployment = Deployment::start_with(
            WyrdTestServer::builder()
                .with_verification_runtime_for_test()
                .with_gateway_provider_root_for_test(
                    upstream.uri().parse().expect("upstream URL parses"),
                ),
        )
        .await;
        configure_gateway(&deployment.admin()).await;
        let cards = deployment.cards().await;
        let marker = format!("MARKER-{:016x}", RandomState::new().hash_one(0_u8));
        let pdf = std::fs::read_to_string(fixture("cards/artifact_workspaces/marked-policy.pdf"))
            .expect("the marked policy is ASCII")
            .replace("MARKER-0000000000000000", &marker);
        let source = TempDir::new().expect("source directory creates");
        let file = source.path().join("policy.pdf");
        std::fs::write(&file, &pdf).expect("policy writes");
        let metadata: Metadata =
            serde_json::from_value(json!({ "name": "raw-policy", "version": "1.0.0" }))
                .expect("metadata parses");
        let spec = ArtifactSpec {
            artifact_kind: "file".to_owned(),
            ..ArtifactSpec::default()
        };
        let policy = cards
            .upload_artifact(source.path(), metadata, spec)
            .await
            .expect("the policy uploads");
        let inventory = cards
            .list_artifacts(CardSelector::exact(policy.clone()))
            .await
            .expect("the inventory reads");
        let files: Vec<(&str, i64)> = inventory
            .artifacts
            .iter()
            .map(|each| (each.relative_path.as_str(), each.size_bytes))
            .collect();
        assert_eq!(
            files,
            [(
                "policy.pdf",
                i64::try_from(pdf.len()).expect("the size fits")
            )],
            "only the original"
        );
        let registered = cards
            .get(CardSelector::exact(policy.clone()))
            .await
            .expect("the policy reads");
        let wyrd_ai::Spec::Artifact(artifact) = registered.spec else {
            panic!("the uploaded policy is an Artifact");
        };
        assert!(
            artifact.metadata.is_empty(),
            "no extraction report: {artifact:?}"
        );
        let desk = declare(&cards, "cards/artifact_workspaces/raw-pdf-desk.yaml").await;
        let bundle = pull(&cards, &desk.root).await;
        let state_as = |key: String| {
            WyrdState::from_path_with(bundle.path().join("bundle"), deployment.client(&key))
                .expect("bundle loads offline")
        };
        let judge = state_as(
            deployment
                .granted_key("raw_pdf_judge", &grants(json!("all")))
                .await,
        );
        let denied = state_as(
            deployment
                .granted_key("raw_pdf_denied", &grants(json!({ "tool": "fs.list" })))
                .await,
        );
        let search_read = |path: &str| {
            vec![
                tool_call(
                    "call-search",
                    "fs.search",
                    &json!({ "query": "escalate", "path": path, "view": "evidence" }),
                ),
                tool_call(
                    "call-read",
                    "fs.read",
                    &json!({ "path": path, "view": "evidence" }),
                ),
            ]
        };
        let mounted = "/inputs/policy.pdf";
        let cited = Citation {
            slot: "policy".parse().expect("slot name"),
            locator: Some(Locator::Page(2)),
            quote: Some(format!("Outages escalate with code {marker}.")),
        };
        let check = "raw-pdf-desk-check";
        for input in [
            Input::from(ArtifactRef::new(policy.clone(), None)),
            Input::from(ArtifactRef::new(policy.clone(), None)),
            Input::from(File::path(file.clone())),
        ] {
            let (result, requests) =
                verify_raw_pdf(&upstream, &judge, check, input, search_read(mounted)).await;
            let judged = requirement(&result, "supported");
            assert_eq!(result.outcome.verdict, VerificationVerdict::Passed);
            assert_eq!(judged.outcome, RequirementOutcome::Passed, "{judged:#?}");
            assert_eq!(
                judged.citations,
                std::slice::from_ref(&cited),
                "{judged:#?}"
            );
            assert!(judged.rejected_citations.is_empty(), "{judged:?}");
            let details = deployment.details(result.execution_id).await;
            assert_eq!(
                tools_for(
                    &checked(&details, "supported").tool_calls,
                    ToolRecipient::Model
                ),
                [json!("fs.search"), json!("fs.read")]
            );
            let [first, searched, answered] = &requests[..] else {
                panic!("the judge searches, reads, and answers: {requests:#?}");
            };
            assert!(
                !first.to_string().contains(&marker),
                "only a tool shows the marker"
            );
            let [found] = &pdf_tool_results(searched)[..] else {
                panic!("the first tool call returned: {searched}");
            };
            let [hit] = &found["matches"].as_array().expect("search matches")[..] else {
                panic!("one page matches: {found}");
            };
            assert_eq!(hit["path"], mounted);
            assert_eq!(
                hit["source"],
                json!({ "slot": "policy", "locator": { "page": 2 } })
            );
            assert!(
                hit["text"].as_str().expect("passage").contains(&marker),
                "{hit}"
            );
            let [_, read] = &pdf_tool_results(answered)[..] else {
                panic!("the second tool call returned: {answered}");
            };
            assert_eq!(read["units"][1]["source"], hit["source"]);
            assert!(
                requests
                    .iter()
                    .all(|body| !body.to_string().contains("fs.extract")),
                "no extraction tool is offered or called"
            );
        }

        let source = "import json
path = '/inputs/policy.pdf'
found = await call_tool('fs.search', {'query': 'escalate', 'path': path, 'view': 'evidence'})
read = await call_tool('fs.read', {'path': path, 'view': 'evidence'})
page = found['matches'][0]['source']
[unit] = [unit for unit in read['units'] if unit['source'] == page]
print(json.dumps(unit))";
        let (result, requests) = verify_raw_pdf(
            &upstream,
            &judge,
            "raw-pdf-desk-code",
            Input::from(ArtifactRef::new(policy, None)),
            vec![tool_call(
                "call-code",
                "code.run",
                &json!({"source": source}),
            )],
        )
        .await;
        let judged = requirement(&result, "supported");
        assert_eq!(
            result.outcome.verdict,
            VerificationVerdict::Passed,
            "{judged:#?}"
        );
        assert_eq!(judged.citations, [cited]);
        assert!(judged.rejected_citations.is_empty());
        let details = deployment.details(result.execution_id).await;
        let records = &checked(&details, "supported").tool_calls;
        assert_eq!(
            tools_for(records, ToolRecipient::Model),
            [json!("code.run")]
        );
        assert_eq!(
            tools_for(records, ToolRecipient::Code),
            [json!("fs.search"), json!("fs.read")]
        );
        assert!(
            records.iter().all(|call| call.error.is_none()),
            "{records:?}"
        );
        assert!(
            requests
                .iter()
                .all(|body| !body.to_string().contains("fs.extract"))
        );

        for (state, calls, code, rule) in [
            (&denied, search_read(mounted), DENIED, None),
            (
                &judge,
                search_read("/inputs/missing.pdf"),
                "WYRD_SPEC_400_VALIDATION",
                Some("workspace_missing"),
            ),
            (
                &judge,
                vec![tool_call(
                    "call-extract",
                    "fs.extract",
                    &json!({"path": mounted, "output_path": "/work/policy.json"}),
                )],
                "WYRD_AGENT_404_TOOL_NOT_IN_AGENT",
                None,
            ),
        ] {
            let expected = calls.len();
            let (result, requests) = verify_raw_pdf(
                &upstream,
                state,
                check,
                Input::from(File::path(file.clone())),
                calls,
            )
            .await;
            let judged = requirement(&result, "supported");
            assert_eq!(result.outcome.verdict, VerificationVerdict::Inconclusive);
            assert_eq!(
                judged.outcome,
                RequirementOutcome::Inconclusive,
                "{judged:#?}"
            );
            assert!(judged.citations.is_empty(), "{judged:?}");
            let returned = pdf_tool_results(requests.last().expect("the judge was asked"));
            assert_eq!(returned.len(), expected, "{returned:?}");
            for refusal in returned {
                assert_eq!(refusal["code"], code, "{refusal}");
                assert_eq!(refusal["details"]["rule"].as_str(), rule, "{refusal}");
            }
            assert!(
                requests
                    .iter()
                    .all(|body| !body.to_string().contains(&marker)),
                "no refused path hands the marker to the model"
            );
            assert!(
                !serde_json::to_string(judged)
                    .expect("requirement serializes")
                    .contains(&marker),
                "no refused path hands the marker to the caller"
            );
        }
        deployment.shutdown().await;
    }
}
