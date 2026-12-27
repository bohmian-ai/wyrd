//! Agent steps, their declared tools and execution routes.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use skald_prompt::{
    AnthropicOptions, GeminiOptions, OpenAiResponsesOptions, anthropic, gemini, openai_responses,
};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoice, OpenAiChatMessage, OpenAiChatResponse, OpenAiToolCall, OpenAiToolFunctionCall,
};
use skald_spec::{ProviderName, ProviderRequest, ProviderResponse};
use skald_tool::{AgentTool, ToolError, ToolRegistry};
use tokio::time::Instant;
use vala_verify_agent::{AgentToolset, ToolSession};
use vala_verify_eval::{BlockError, CallInput, ToolCallsOwner};
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::card::agent::{BuiltinTool, ExecutionRoute};
use wyrd_spec::reference::CardRef;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{CallProvenance, Producer, ToolRecipient};

use crate::support::{
    FixedRead, FixedToolset, agent, check, executor, input, limits, once, openai_text_response,
    read_call, recording, recording_as, step, step_recording, structured_prompt, text_prompt, tid,
};

/// A step Agent with a structured Prompt returns its schema-valid answer and
/// names its effective route.
///
/// # Panics
/// Panics when the output or provenance differs.
#[tokio::test(flavor = "multi_thread")]
async fn step_agent_returns_structured_output() {
    let executor = executor(vec![openai_text_response(r#"{"passed": true}"#)]);
    let output = step(
        &executor,
        &agent(structured_prompt(), &[]),
        input("response", json!("ok")),
    )
    .await
    .expect("the step runs");
    assert_eq!(output.output, json!({"passed": true}));
    assert_eq!(
        output.provenance,
        Some(CallProvenance::Agent {
            agent: None,
            prompt: None,
            route: ExecutionRoute::Native {},
        })
    );
}

/// A structured answer still violating the Prompt's response schema when
/// the budget runs out is terminal with the stable code and no answer
/// content; within the budget it is repaired.
///
/// # Panics
/// Panics when the invalid answer is accepted, retryable, or echoed, or the
/// repaired answer is refused.
#[tokio::test(flavor = "multi_thread")]
async fn step_agent_rejects_schema_violation() {
    let invalid = || openai_text_response(r#"{"passed": "s3cr3t-value", "s3cr3t-key": 1}"#);
    let exhausted = executor(vec![invalid()]);
    let error = step(
        &exhausted,
        &once(agent(structured_prompt(), &[])),
        input("response", json!("ok")),
    )
    .await
    .expect_err("the answer violates the schema");
    let BlockError::Terminal { reason } = &error else {
        panic!("expected terminal, got {error}");
    };
    assert!(
        reason.starts_with("WYRD_AGENT_422_STRUCTURED_INVALID: "),
        "{reason}"
    );
    assert!(!reason.contains("s3cr3t"), "{reason}");

    let repaired = executor(vec![invalid(), openai_text_response(r#"{"passed": true}"#)]);
    let output = step(
        &repaired,
        &agent(structured_prompt(), &[]),
        input("response", json!("ok")),
    )
    .await
    .expect("the repaired answer is accepted");
    assert_eq!(output.output, json!({"passed": true}));
}

/// Inputs must equal the Prompt placeholders.
///
/// # Panics
/// Panics when a mismatched input reaches the provider.
#[tokio::test(flavor = "multi_thread")]
async fn agent_inputs_must_match_placeholders() {
    let executor = executor(Vec::new());
    let error = step(
        &executor,
        &agent(text_prompt(), &[]),
        input("other", json!("x")),
    )
    .await
    .expect_err("the input names no placeholder");
    assert!(matches!(error, BlockError::Terminal { .. }), "{error}");
}

/// A step Agent calls its declared built-in, and the call is recorded with
/// the returned bytes' digest.
///
/// # Panics
/// Panics when the tool call or final answer is missing.
#[tokio::test(flavor = "multi_thread")]
async fn step_agent_records_declared_tool_calls() {
    let executor = executor(vec![read_call(), openai_text_response("revenue is 42")])
        .with_toolset(Arc::new(FixedToolset));
    let calls = ToolCallsOwner::default();
    let output = step_recording(
        &executor,
        &agent(text_prompt(), &["fs.read"]),
        input("document", json!("report")),
        &calls,
    )
    .await
    .expect("the step runs");
    assert_eq!(output.output, json!("revenue is 42"));
    let returned = json!({"text": "revenue is 42"}).to_string();
    let records = calls.settled();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.tool, BuiltinTool::FsRead);
    assert_eq!(record.arguments, json!({"path": "/inputs/report.txt"}));
    assert_eq!(record.recipient, ToolRecipient::Model);
    assert_eq!(
        record.output_sha256,
        Some(Sha256Hex::digest(returned.as_bytes()))
    );
    assert_eq!(record.returned_bytes, returned.len() as u64);
}

/// Every name a request's `tools` declares, at any depth, in order.
fn declared_tools(request: &ProviderRequest) -> Vec<String> {
    fn walk(value: &Value, names: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(name)) = map.get("name") {
                    names.push(name.clone());
                }
                for (key, child) in map {
                    if key != "parameters" && key != "input_schema" {
                        walk(child, names);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, names)),
            _ => {}
        }
    }
    let body = serde_json::to_value(request).expect("request serializes");
    let mut names = Vec::new();
    walk(&body["body"]["tools"], &mut names);
    names
}

/// Every tool-capable provider adapter carries the three discovery controls
/// and their typed results, not only OpenAI chat.
///
/// For Anthropic Messages, OpenAI Responses and Gemini, an Agent step that
/// selected `fs.read` asks `wyrd_describe_tool` and `wyrd_tool` in one
/// turn, then answers. Each request offers exactly the three controls in
/// that provider's own tool form and never the selected tool; the follow-up
/// request returns the described definition and the read text; only the
/// invocation is recorded, as `fs.read` sent to the model.
///
/// # Panics
/// Panics when a prompt does not build, a scripted response does not
/// decode, the step fails, or an assertion above does not hold.
#[tokio::test(flavor = "multi_thread")]
async fn every_tool_capable_provider_carries_the_controls() {
    let read = json!({"tool": "fs.read", "arguments": {"path": "/inputs/report.txt"}});
    let describe = json!({"tool": "fs.read"});
    let decode = |value: Value| -> ProviderResponse {
        serde_json::from_value(value).expect("scripted response decodes")
    };
    let usage = json!({"input_tokens": 1, "output_tokens": 1});
    let cases = [
        (
            "anthropic",
            ProviderName::Anthropic,
            anthropic(
                "claude-test",
                AnthropicOptions {
                    messages: vec!["Summarize: {{document}}".to_owned()],
                    ..AnthropicOptions::default()
                },
            ),
            [
                json!({
                    "id": "m1", "type": "message", "role": "assistant", "model": "claude-test",
                    "content": [
                        {"type": "tool_use", "id": "toolu_d", "name": "wyrd_describe_tool", "input": describe},
                        {"type": "tool_use", "id": "toolu_r", "name": "wyrd_tool", "input": read},
                    ],
                    "stop_reason": "tool_use", "stop_sequence": null, "usage": usage,
                }),
                json!({
                    "id": "m2", "type": "message", "role": "assistant", "model": "claude-test",
                    "content": [{"type": "text", "text": "revenue is 42"}],
                    "stop_reason": "end_turn", "stop_sequence": null, "usage": usage,
                }),
            ],
        ),
        (
            "responses",
            ProviderName::OpenAi,
            openai_responses(
                "gpt-test",
                OpenAiResponsesOptions {
                    messages: vec!["Summarize: {{document}}".to_owned()],
                    ..OpenAiResponsesOptions::default()
                },
            ),
            [
                json!({
                    "id": "r1", "object": "response", "model": "gpt-test", "status": "completed",
                    "created_at": 0,
                    "output": [
                        {"type": "function_call", "call_id": "call_d", "name": "wyrd_describe_tool",
                         "arguments": describe.to_string()},
                        {"type": "function_call", "call_id": "call_r", "name": "wyrd_tool",
                         "arguments": read.to_string()},
                    ],
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
                }),
                json!({
                    "id": "r2", "object": "response", "model": "gpt-test", "status": "completed",
                    "created_at": 0,
                    "output": [{"type": "message", "role": "assistant",
                                "content": [{"type": "output_text", "text": "revenue is 42"}]}],
                    "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2},
                }),
            ],
        ),
        (
            "gemini",
            ProviderName::Google,
            gemini(
                "gemini-test",
                GeminiOptions {
                    messages: vec!["Summarize: {{document}}".to_owned()],
                    ..GeminiOptions::default()
                },
            ),
            [
                json!({
                    "candidates": [{"index": 0, "finish_reason": "STOP", "safety_ratings": [],
                        "content": {"role": "model", "parts": [
                            {"function_call": {"name": "wyrd_describe_tool", "args": describe}},
                            {"function_call": {"name": "wyrd_tool", "args": read}},
                        ]}}],
                    "usage_metadata": {"prompt_token_count": 1, "candidates_token_count": 1,
                                       "total_token_count": 2},
                }),
                json!({
                    "candidates": [{"index": 0, "finish_reason": "STOP", "safety_ratings": [],
                        "content": {"role": "model", "parts": [{"text": "revenue is 42"}]}}],
                    "usage_metadata": {"prompt_token_count": 1, "candidates_token_count": 1,
                                       "total_token_count": 2},
                }),
            ],
        ),
    ];

    for (label, name, prompt, script) in cases {
        let prompt = prompt.expect("prompt builds");
        let (executor, provider) = recording_as(name, script.into_iter().map(decode).collect());
        let executor = executor.with_toolset(Arc::new(FixedToolset));
        let calls = ToolCallsOwner::default();
        let output = step_recording(
            &executor,
            &agent(prompt, &["fs.read"]),
            input("document", json!("report")),
            &calls,
        )
        .await
        .unwrap_or_else(|error| panic!("{label}: the step runs: {error}"));
        assert_eq!(output.output, json!("revenue is 42"), "{label}");

        let requests = provider.requests.lock().expect("unpoisoned").clone();
        assert_eq!(requests.len(), 2, "{label}");
        for request in &requests {
            assert_eq!(
                declared_tools(request),
                ["wyrd_search_tools", "wyrd_describe_tool", "wyrd_tool"],
                "{label}: only the controls are offered"
            );
        }
        let follow_up = serde_json::to_string(&requests[1]).expect("request serializes");
        assert!(
            follow_up.contains("read a workspace file") && follow_up.contains("revenue is 42"),
            "{label}: both typed results reach the model: {follow_up}"
        );
        let records = calls.settled();
        assert_eq!(
            records
                .iter()
                .map(|record| (record.tool.clone(), record.recipient))
                .collect::<Vec<_>>(),
            [(BuiltinTool::FsRead.into(), ToolRecipient::Model)],
            "{label}: only the invocation is recorded, under its own identity"
        );
    }
}

/// A selected external tool whose description and schema name sentinel
/// `index`, so any leak of it into a request is visible.
struct Sentinel(usize);

#[async_trait]
impl AgentTool for Sentinel {
    /// A shared name; each binding names its own upstream tool.
    fn name(&self) -> &'static str {
        "sentinel"
    }

    /// A fixed description.
    fn description(&self) -> &'static str {
        "sentinel catalog entry"
    }

    /// A schema with this sentinel's own property.
    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {format!("sentinel_field_{}", self.0): {}}})
    }

    /// Any object.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Never called.
    ///
    /// # Errors
    /// Never fails.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Ok(json!({}))
    }
}

/// A toolset binding [`FixedRead`] and the given number of selected
/// sentinel external tools of one registered `Mcp` Card.
struct SentinelToolset(usize);

#[async_trait]
impl AgentToolset for SentinelToolset {
    /// Open a session holding [`FixedRead`] and the sentinels.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses its one tool or the fixed UID
    /// is invalid.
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
            .register(Arc::new(FixedRead))
            .expect("one tool registers");
        let card: CardRef = serde_json::from_value(json!({
            "kind": "Mcp", "name": "sentinels", "version": "1.0.0",
            "uid": "01900000-0000-7000-8000-000000000002",
        }))
        .expect("a fixed Card reference");
        let external = (0..self.0)
            .map(|index| vala_verify_agent::ExternalBinding {
                tool: wyrd_spec::card::agent::ExternalTool {
                    mcp_card_uid: card.uid.clone().expect("the reference has a UID"),
                    tool: format!("sentinel_{index:03}"),
                },
                card: card.clone(),
                inner: Arc::new(Sentinel(index)),
            })
            .collect();
        Ok(ToolSession::new(registry, limits(), Box::new(())).with_external(external))
    }
}

/// Growing an Agent's selected catalog leaves its prepared provider request
/// unchanged, while every entry stays reachable through bounded search.
///
/// The same `fs.read` Agent runs once with no extra tools and once with 200
/// selected sentinel tools; each first asks `wyrd_search_tools` for
/// sentinels, then answers. The two first requests send identical tool
/// definitions and messages and name no sentinel. The search over 200
/// returns a bounded page of 5 sentinels, within the session result limit,
/// with a cursor for the rest; over none it returns no entries.
///
/// # Panics
/// Panics when a step fails or an assertion above does not hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_grown_catalog_leaves_the_prepared_request_unchanged() {
    let search = || {
        ProviderResponse::OpenAiChatCompletion(OpenAiChatResponse {
            id: "resp_search".to_owned(),
            object: "chat.completion".to_owned(),
            created: 0,
            model: "gpt-test".to_owned(),
            choices: vec![OpenAiChatChoice {
                index: 0,
                message: OpenAiChatMessage {
                    role: "assistant".to_owned(),
                    tool_calls: Some(vec![OpenAiToolCall {
                        id: "call_search".to_owned(),
                        kind: "function".to_owned(),
                        function: OpenAiToolFunctionCall {
                            name: "wyrd_search_tools".to_owned(),
                            arguments: json!({"query": "sentinel", "limit": 5}).to_string(),
                        },
                    }]),
                    ..Default::default()
                },
                finish_reason: Some("tool_calls".to_owned()),
                logprobs: None,
            }],
            usage: None,
            system_fingerprint: None,
            service_tier: None,
        })
    };
    let mut prepared = Vec::new();
    let mut pages = Vec::new();
    for sentinels in [0, 200] {
        let (executor, provider) = recording(vec![search(), openai_text_response("done")]);
        let executor = executor.with_toolset(Arc::new(SentinelToolset(sentinels)));
        step_recording(
            &executor,
            &agent(text_prompt(), &["fs.read"]),
            input("document", json!("report")),
            &ToolCallsOwner::default(),
        )
        .await
        .expect("the step runs");
        let requests = provider.requests.lock().expect("unpoisoned").clone();
        let first = serde_json::to_value(&requests[0]).expect("request serializes");
        assert!(
            !first.to_string().contains("sentinel"),
            "{sentinels}: no sentinel reaches the first request"
        );
        prepared.push((
            first["body"]["tools"].clone(),
            first["body"]["messages"].clone(),
        ));
        let follow_up = serde_json::to_value(&requests[1]).expect("request serializes");
        let result = follow_up["body"]["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .find(|message| message["tool_call_id"] == "call_search")
            .expect("the search result is sent")["content"]
            .clone();
        let text = result
            .as_str()
            .map_or_else(|| result.to_string(), str::to_owned);
        let page: Value = serde_json::from_str(&text).expect("the page is JSON");
        pages.push(page);
    }
    assert_eq!(
        prepared[0], prepared[1],
        "the prepared request does not grow"
    );
    let found = |page: &Value| -> Vec<String> {
        page["tools"]
            .as_array()
            .expect("a page of tools")
            .iter()
            .filter_map(|tool| tool["tool"].as_str().map(str::to_owned))
            .collect()
    };
    assert_eq!(found(&pages[0]), Vec::<String>::new(), "{}", pages[0]);
    assert!(pages[0]["next_cursor"].is_null(), "{}", pages[0]);
    let page = found(&pages[1]);
    assert_eq!(page.len(), 5, "{}", pages[1]);
    assert!(
        page.iter()
            .all(|tool| tool.starts_with("sentinels.sentinel_")),
        "{page:?}"
    );
    assert!(
        pages[1]["next_cursor"].is_string(),
        "the rest are a cursor away: {}",
        pages[1]
    );
}

/// A toolset whose `fs.read` returns an image beside its text, and which
/// binds `shared` external tools under one catalog ID.
struct MediaToolset {
    /// External tools bound under the same name.
    shared: usize,
}

/// [`FixedRead`] returning a chart image with its text for a model's call.
struct ChartRead;

#[async_trait]
impl AgentTool for ChartRead {
    /// The built-in wire name.
    fn name(&self) -> &'static str {
        "fs.read"
    }

    /// Fixed description.
    fn description(&self) -> &'static str {
        "Read a chart."
    }

    /// Any object.
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// Any object.
    fn output_schema(&self) -> Value {
        json!({"type": "object"})
    }

    /// The text alone.
    ///
    /// # Errors
    /// Never fails.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Ok(json!({"text": "revenue is 42"}))
    }

    /// The text with the chart image.
    ///
    /// # Errors
    /// Never fails.
    async fn invoke_content(
        &self,
        _call_id: &str,
        _args: Value,
    ) -> Result<skald_tool::ToolOutput, ToolError> {
        Ok(skald_tool::ToolOutput {
            value: json!({"text": "revenue is 42"}),
            media: vec![chart()],
        })
    }
}

/// The image [`ChartRead`] returns.
fn chart() -> skald_spec::MediaRef {
    skald_spec::MediaRef {
        kind: skald_spec::MediaKind::Image,
        source: skald_spec::MediaSource::Base64 {
            mime_type: "image/png".to_owned(),
            data: "iVBORw0KGgo=".to_owned(),
        },
    }
}

#[async_trait]
impl AgentToolset for MediaToolset {
    /// Open a session holding [`ChartRead`] and the shared-name external
    /// tools.
    ///
    /// # Errors
    /// Never fails.
    ///
    /// # Panics
    /// Panics when the empty registry refuses its one tool or the fixed UID
    /// is invalid.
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
            .register(Arc::new(ChartRead))
            .expect("one tool registers");
        let card: wyrd_spec::reference::CardRef = serde_json::from_value(json!({
            "kind": "Mcp", "name": "mlflow", "version": "1.0.0",
            "uid": "01900000-0000-7000-8000-000000000001",
        }))
        .expect("a fixed Card reference");
        let external = (0..self.shared)
            .map(|_| vala_verify_agent::ExternalBinding {
                tool: wyrd_spec::card::agent::ExternalTool {
                    mcp_card_uid: card.uid.clone().expect("the reference has a UID"),
                    tool: "search".to_owned(),
                },
                card: card.clone(),
                inner: Arc::new(FixedRead),
            })
            .collect();
        Ok(ToolSession::new(registry, limits(), Box::new(())).with_external(external))
    }
}

/// A bound tool's image is delivered with its value: the record's bytes
/// and digest cover both. Two bindings sharing one catalog ID are refused
/// before any model call.
///
/// # Panics
/// Panics when the image is dropped or the shared name is accepted.
#[tokio::test(flavor = "multi_thread")]
async fn bound_tools_deliver_media_and_refuse_a_shared_name() {
    let executor = executor(vec![read_call(), openai_text_response("revenue is 42")])
        .with_toolset(Arc::new(MediaToolset { shared: 1 }));
    let calls = ToolCallsOwner::default();
    step_recording(
        &executor,
        &agent(text_prompt(), &["fs.read"]),
        input("document", json!("report")),
        &calls,
    )
    .await
    .expect("the step runs");
    let returned = format!(
        "{}{}",
        json!({"text": "revenue is 42"}),
        serde_json::to_string(&[chart()]).expect("media encodes")
    );
    let records = calls.settled();
    assert_eq!(
        records[0].output_sha256,
        Some(Sha256Hex::digest(returned.as_bytes())),
        "the image is delivered and counted with the value"
    );
    assert_eq!(records[0].returned_bytes, returned.len() as u64);

    let shared = self::executor(Vec::new()).with_toolset(Arc::new(MediaToolset { shared: 2 }));
    let error = step(
        &shared,
        &agent(text_prompt(), &["fs.read"]),
        input("document", json!("x")),
    )
    .await
    .expect_err("two tools share one name");
    assert!(
        matches!(&error, BlockError::Terminal { reason } if reason.contains("both named")),
        "{error}"
    );
}

/// An undeclared built-in name is refused before any model call.
///
/// # Panics
/// Panics when the unknown tool is accepted.
#[tokio::test(flavor = "multi_thread")]
async fn step_agent_refuses_unknown_tool() {
    let executor = executor(Vec::new()).with_toolset(Arc::new(FixedToolset));
    let error = step(
        &executor,
        &agent(text_prompt(), &["shell.exec"]),
        input("document", json!("x")),
    )
    .await
    .expect_err("the tool is not a built-in");
    assert!(matches!(error, BlockError::Terminal { .. }), "{error}");
}

/// A per-call route override replaces the declared route: a gateway override
/// on a host without a gateway is refused rather than run natively.
///
/// # Panics
/// Panics when the declared native route runs.
#[tokio::test(flavor = "multi_thread")]
async fn route_override_replaces_declared_route() {
    let executor =
        executor(vec![openai_text_response("ignored")]).with_route_overrides(BTreeMap::from([(
            tid("summarize"),
            ExecutionRoute::WyrdGateway {
                deployment: "prod".parse().expect("static deployment"),
            },
        )]));
    let error = step(
        &executor,
        &agent(text_prompt(), &[]),
        input("document", json!("x")),
    )
    .await
    .expect_err("the override needs a gateway");
    assert!(matches!(error, BlockError::Terminal { .. }), "{error}");
}

/// Only a step Agent publishes: a check whose Agent declares `publish` is
/// refused before its model or any tool is reached.
///
/// # Panics
/// Panics when the check runs or is refused for anything else.
#[tokio::test(flavor = "multi_thread")]
async fn a_check_never_opens_publish() {
    let publisher = agent(structured_prompt(), &["publish"]);
    let answer = openai_text_response(r#"{"passed": true}"#);
    let run = executor(vec![answer]).with_toolset(Arc::new(FixedToolset));
    let refused = check(&run, &publisher, input("response", json!("ok"))).await;
    assert!(
        matches!(&refused, Err(BlockError::Terminal { reason }) if reason.contains("publish")),
        "{refused:?}"
    );
}
