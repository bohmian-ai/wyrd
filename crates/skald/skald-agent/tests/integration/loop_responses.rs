//! OpenAI Responses requests drive the Agent tool loop in their native shape.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use skald_agent::{
    Agent, ConversationTurn, FinishReason, Journal, JournalError, JournalEvent, Role, SessionError,
    SessionId, SessionMemory, SessionTurn,
};
use skald_prompt::Prompt;
use skald_runtime::{MockProvider, ProviderRegistry};
use skald_spec::wire::openai_responses::{
    OpenAiReasoningSummaryPart, OpenAiResponseContentPart, OpenAiResponseItem,
    OpenAiResponsesFunctionTool, OpenAiResponsesRequest, OpenAiResponsesResponse,
    OpenAiResponsesSettings, OpenAiResponsesTool,
};
use skald_spec::{
    MessageNum, Prompt as SpecPrompt, ProviderName, ProviderRequest, ProviderResponse,
};
use skald_tool::{AgentTool, ToolError};

/// Tool returning a fixed answer so the second request is fully predictable.
struct LookupTool;

#[async_trait]
impl AgentTool for LookupTool {
    /// Tool name the scripted function call targets.
    fn name(&self) -> &'static str {
        "lookup"
    }

    /// Fixed description emitted into the Responses tool declaration.
    fn description(&self) -> &'static str {
        "returns a fixed answer"
    }

    /// Accepts any object.
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    /// Any output.
    fn output_schema(&self) -> Value {
        json!({})
    }

    /// Returns the fixed answer.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Ok(json!({ "answer": 42 }))
    }
}

/// Responses request with `input` items and, when set, the lookup tool.
fn responses_request(input: Vec<OpenAiResponseItem>, tools: bool) -> ProviderRequest {
    ProviderRequest::OpenAiResponses(OpenAiResponsesRequest {
        model: "gpt-4o".to_owned(),
        input: input.into(),
        instructions: Some("be helpful".to_owned()),
        text: None,
        tools: tools.then(|| {
            vec![OpenAiResponsesTool::Function(OpenAiResponsesFunctionTool {
                name: "lookup".to_owned(),
                description: Some("returns a fixed answer".to_owned()),
                parameters: json!({ "type": "object" }).as_object().cloned(),
                strict: None,
            })]
        }),
        tool_choice: None,
        parallel_tool_calls: None,
        previous_response_id: None,
        stream: None,
        settings: OpenAiResponsesSettings::default(),
    })
}

/// Responses answer carrying `output` items.
pub(crate) fn responses_answer(output: Vec<OpenAiResponseItem>) -> ProviderResponse {
    ProviderResponse::OpenAiResponses(OpenAiResponsesResponse {
        id: "resp".to_owned(),
        object: "response".to_owned(),
        model: "gpt-4o".to_owned(),
        status: "completed".to_owned(),
        created_at: 0,
        output,
        usage: None,
        previous_response_id: None,
    })
}

/// Message item with one text part.
pub(crate) fn message(role: &str, part: OpenAiResponseContentPart) -> OpenAiResponseItem {
    OpenAiResponseItem::Message {
        role: role.to_owned(),
        content: vec![part],
    }
}

/// The scripted reasoning item, carrying its replay identity and state.
fn reasoning() -> OpenAiResponseItem {
    OpenAiResponseItem::Reasoning {
        id: Some("rs_1".to_owned()),
        summary: vec![OpenAiReasoningSummaryPart::SummaryText {
            text: "checked".to_owned(),
        }],
        encrypted_content: Some("opaque".to_owned()),
    }
}

/// The scripted function call.
fn lookup_call() -> OpenAiResponseItem {
    OpenAiResponseItem::FunctionCall {
        call_id: "c1".to_owned(),
        name: "lookup".to_owned(),
        namespace: None,
        arguments: r#"{"q":"x"}"#.to_owned(),
    }
}

/// A Responses Agent calls a tool and the next request replays the user
/// input, the returned reasoning item, the function call, and its output as
/// native input items in provider order.
///
/// # Panics
/// Panics when the Prompt does not build, the mock sees another request, or
/// the run fails or ends otherwise.
#[tokio::test]
async fn agent_run_executes_openai_responses_tool_loop() {
    let user = message(
        "user",
        OpenAiResponseContentPart::InputText {
            text: "hello".to_owned(),
        },
    );
    let mock = MockProvider::new(ProviderName::OpenAi)
        .expect_request(responses_request(vec![user.clone()], true))
        .respond_with(responses_answer(vec![reasoning(), lookup_call()]))
        .expect_request(responses_request(
            vec![
                user,
                reasoning(),
                lookup_call(),
                OpenAiResponseItem::FunctionCallOutput {
                    call_id: "c1".to_owned(),
                    output: r#"{"answer":42}"#.to_owned().into(),
                },
            ],
            true,
        ))
        .respond_with(responses_answer(vec![message(
            "assistant",
            OpenAiResponseContentPart::OutputText {
                text: "done".to_owned(),
            },
        )]));
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(mock.clone()));
    let prompt = Prompt::from_native(
        SpecPrompt::new(responses_request(Vec::new(), false), "gpt-4o")
            .expect("Responses prompt builds"),
    );
    let agent = Agent::new(prompt)
        .with_id("r")
        .add_tool(Arc::new(LookupTool));

    let run = agent
        .run_with(&providers, None, "hello")
        .await
        .expect("Responses loop runs");

    assert_eq!(run.finish_reason, FinishReason::ModelStopped);
    assert_eq!(run.iterations, 2);
    assert_eq!(run.output, "done");
    assert_eq!(mock.remaining(), 0);
    assert!(run.conversation.turns().iter().all(|turn| !matches!(
        turn,
        ConversationTurn::Assistant { message } if !matches!(message, MessageNum::OpenAiResponses(_))
    )));
}

/// Ordinary tool with a configurable name that counts its invocations.
struct CountedTool {
    /// The name the Agent attaches it under.
    name: &'static str,
    /// How often it ran.
    runs: Arc<AtomicUsize>,
}

#[async_trait]
impl AgentTool for CountedTool {
    /// The configured name.
    fn name(&self) -> &str {
        self.name
    }

    /// Fixed description.
    fn description(&self) -> &'static str {
        "counts its invocations"
    }

    /// Accepts any object.
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    /// Any output.
    fn output_schema(&self) -> Value {
        json!({})
    }

    /// Counts the invocation.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(json!({}))
    }
}

/// A call to `lookup` in namespace `crm` is refused before any tool runs, even
/// with ordinary tools attached under both spellings it could be mistaken for.
/// An ordinary call to the dotted name still runs that tool.
///
/// # Panics
/// Panics when a namespaced call runs a tool or ends otherwise than refused.
#[tokio::test]
async fn namespaced_call_never_runs_an_ordinary_tool() {
    let call = |id: &str, namespace: Option<&str>, name: &str| OpenAiResponseItem::FunctionCall {
        call_id: id.to_owned(),
        name: name.to_owned(),
        namespace: namespace.map(str::to_owned),
        arguments: "{}".to_owned(),
    };
    let runs = Arc::new(AtomicUsize::new(0));
    let run = async |output: Vec<OpenAiResponseItem>| {
        let mock = MockProvider::new(ProviderName::OpenAi);
        mock.push_response(responses_answer(output));
        mock.push_response(responses_answer(vec![message(
            "assistant",
            OpenAiResponseContentPart::OutputText {
                text: "done".to_owned(),
            },
        )]));
        let mut providers = ProviderRegistry::new();
        providers.register(Arc::new(mock));
        let prompt = Prompt::from_native(
            SpecPrompt::new(responses_request(Vec::new(), false), "gpt-4o")
                .expect("Responses prompt builds"),
        );
        let agent = ["crm.lookup", "lookup"].into_iter().fold(
            Agent::new(prompt).with_id("r"),
            |agent, name| {
                agent.add_tool(Arc::new(CountedTool {
                    name,
                    runs: Arc::clone(&runs),
                }))
            },
        );
        agent.run_with(&providers, None, "hello").await
    };

    // The ordinary sibling call must not run either: the answer is refused whole.
    let refused = run(vec![
        call("c1", None, "crm.lookup"),
        call("c2", Some("crm"), "lookup"),
    ])
    .await
    .expect_err("a namespaced call has no attached tool");

    assert_eq!(refused.code(), "SKALD_AGENT_404_TOOL_NOT_IN_AGENT");
    assert_eq!(
        refused.to_string(),
        "tool 'lookup (namespace crm)' is not attached to this agent"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 0);

    let answered = run(vec![call("c1", None, "crm.lookup")])
        .await
        .expect("an ordinary dotted name runs");
    assert_eq!(answered.output, "done");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

/// Session memory replaying one prior assistant turn.
struct PriorTurnSession;

#[async_trait]
impl SessionMemory for PriorTurnSession {
    /// The single prior assistant turn.
    async fn recent(
        &self,
        _session_id: &SessionId,
        _limit: usize,
    ) -> Result<Vec<SessionTurn>, SessionError> {
        Ok(vec![SessionTurn {
            role: Role::Assistant,
            content: "earlier".to_owned(),
            call_id: None,
            media: Vec::new(),
            failed: false,
            exchange: None,
            compaction: None,
        }])
    }

    /// Drops appended turns.
    async fn append(
        &self,
        _session_id: &SessionId,
        _turn: SessionTurn,
    ) -> Result<(), SessionError> {
        Ok(())
    }
}

/// A Responses Agent seeds prior session turns as native Responses output
/// messages ahead of the new user input.
///
/// # Panics
/// Panics when the Prompt does not build, the mock sees another request, or
/// the run fails.
#[tokio::test]
async fn responses_session_turns_seed_native_items() {
    let mock = MockProvider::new(ProviderName::OpenAi)
        .expect_request(responses_request(
            vec![
                message(
                    "assistant",
                    OpenAiResponseContentPart::OutputText {
                        text: "earlier".to_owned(),
                    },
                ),
                message(
                    "user",
                    OpenAiResponseContentPart::InputText {
                        text: "hello".to_owned(),
                    },
                ),
            ],
            false,
        ))
        .respond_with(responses_answer(vec![message(
            "assistant",
            OpenAiResponseContentPart::OutputText {
                text: "again".to_owned(),
            },
        )]));
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(mock.clone()));
    let prompt = Prompt::from_native(
        SpecPrompt::new(responses_request(Vec::new(), false), "gpt-4o")
            .expect("Responses prompt builds"),
    );
    let agent = Agent::new(prompt)
        .with_id("r")
        .with_session(Arc::new(PriorTurnSession));

    let run = agent
        .run_with(&providers, Some(SessionId::new("s")), "hello")
        .await
        .expect("Responses session run");

    assert_eq!(run.output, "again");
    assert_eq!(mock.remaining(), 0);
}

/// Minimal in-memory journal capturing every emitted `JournalEvent`.
#[derive(Default)]
struct CaptureJournal(Mutex<Vec<JournalEvent>>);

#[async_trait]
impl Journal for CaptureJournal {
    async fn append(&self, event: JournalEvent) -> Result<(), JournalError> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event);
        Ok(())
    }
}

/// Malformed tool-call JSON in a Responses turn returns a per-call
/// `SKALD_AGENT_422_TOOL_ARGS` error result, executes valid siblings normally,
/// journals a fixed `_invalid_json` marker instead of raw text, and lets the
/// model recover on the next turn.
///
/// # Panics
/// Panics when the run fails or any paired call/journal invariant does not hold.
#[tokio::test]
async fn responses_malformed_tool_args_recover_per_call_without_aborting() {
    let user = message(
        "user",
        OpenAiResponseContentPart::InputText {
            text: "go".to_owned(),
        },
    );
    let malformed_args = r#"{"secret": "raw-token"  \n \n"#.to_owned();
    let parse_err = serde_json::from_str::<Value>(&malformed_args)
        .expect_err("fixture must be invalid JSON")
        .to_string();
    let expected_err_output = json!({
        "code": "SKALD_AGENT_422_TOOL_ARGS",
        "error": format!(
            "tool 'lookup' arguments invalid: {parse_err}. Emit valid compact JSON arguments matching the tool schema."
        ),
    })
    .to_string();
    let bad_call = OpenAiResponseItem::FunctionCall {
        call_id: "call_bad".to_owned(),
        name: "lookup".to_owned(),
        namespace: None,
        arguments: malformed_args,
    };
    let ok_call = OpenAiResponseItem::FunctionCall {
        call_id: "call_ok".to_owned(),
        name: "lookup".to_owned(),
        namespace: None,
        arguments: "{}".to_owned(),
    };
    let mock = MockProvider::new(ProviderName::OpenAi)
        .expect_request(responses_request(vec![user.clone()], true))
        .respond_with(responses_answer(vec![bad_call.clone(), ok_call.clone()]))
        .expect_request(responses_request(
            vec![
                user,
                bad_call,
                ok_call,
                OpenAiResponseItem::FunctionCallOutput {
                    call_id: "call_bad".to_owned(),
                    output: expected_err_output.into(),
                },
                OpenAiResponseItem::FunctionCallOutput {
                    call_id: "call_ok".to_owned(),
                    output: r#"{"answer":42}"#.to_owned().into(),
                },
            ],
            true,
        ))
        .respond_with(responses_answer(vec![message(
            "assistant",
            OpenAiResponseContentPart::OutputText {
                text: "recovered".to_owned(),
            },
        )]));
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(mock.clone()));
    let journal = Arc::new(CaptureJournal::default());
    let prompt = Prompt::from_native(
        SpecPrompt::new(responses_request(Vec::new(), false), "gpt-4o")
            .expect("Responses prompt builds"),
    );
    let agent = Agent::new(prompt)
        .with_id("r")
        .add_tool(Arc::new(LookupTool))
        .with_journal(Arc::clone(&journal) as Arc<dyn Journal>);

    let run = agent
        .run_with(&providers, None, "go")
        .await
        .expect("run recovers from malformed tool args");

    assert_eq!(run.iterations, 2);
    assert_eq!(run.output, "recovered");
    assert_eq!(mock.remaining(), 0);

    // Paired tool results stay in call order: bad call failed with 422 code, sibling succeeded.
    let tool_results: Vec<(&str, bool, &Value)> = run
        .conversation
        .turns()
        .iter()
        .filter_map(|turn| match turn {
            ConversationTurn::ToolResult {
                call_id,
                ok,
                content,
                ..
            } => Some((call_id.as_str(), *ok, content)),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 2);
    assert_eq!(tool_results[0].0, "call_bad");
    assert!(!tool_results[0].1);
    assert_eq!(tool_results[0].2["code"], "SKALD_AGENT_422_TOOL_ARGS");
    assert_eq!(tool_results[1].0, "call_ok");
    assert!(tool_results[1].1);
    assert_eq!(tool_results[1].2["answer"], 42);

    // Raw malformed text must never reach the journal; a fixed marker is stored instead.
    let events = journal
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let bad_journal_args = events.iter().find_map(|event| match event {
        JournalEvent::ToolCall { call_id, args, .. } if call_id == "call_bad" => Some(args),
        _ => None,
    });
    assert_eq!(bad_journal_args, Some(&json!({ "_invalid_json": true })));
    assert!(
        !format!("{events:?}").contains("raw-token"),
        "raw malformed tool arguments must not be journaled"
    );
}
