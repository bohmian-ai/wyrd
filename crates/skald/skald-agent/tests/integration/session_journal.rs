use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use skald_agent::{
    Agent, AgentError, CallbackOutcome, ConversationTurn, FinishReason, Journal, JournalError,
    JournalEvent, Role, RunConfig, SessionError, SessionId, SessionMemory, SessionTurn,
};
use skald_prompt::{AnthropicOptions, Prompt, anthropic};
use skald_providers::{ProviderError, ProviderStream};
use skald_runtime::{Provider, ProviderRegistry};
use skald_spec::wire::anthropic_messages::{
    AnthropicContentBlock, AnthropicMessagesResponse, AnthropicStopReason, AnthropicUsage,
};
use skald_spec::wire::openai_chat::{
    OpenAiChatChoice, OpenAiChatMessage, OpenAiChatRequest, OpenAiChatResponse, OpenAiChatSettings,
    OpenAiMessageContent, OpenAiToolCall, OpenAiToolFunctionCall,
};
use skald_spec::{Prompt as SpecPrompt, ProviderName, ProviderRequest, ProviderResponse};
use skald_tool::{AgentTool, StructuredInvocationError, ToolError};
use wyrd_spec::error::WyrdError;

#[tokio::test]
async fn session_recent_fires_once_per_run() {
    let session = Arc::new(RecordingSession::new());
    let journal = Arc::new(RecordingJournal::new());
    let provider = RecordingProvider::new(vec![
        openai_tool_call_response(vec![tool_call("c1", "tool_a", json!({}))]),
        openai_text_response("done"),
    ]);
    let providers = registry(provider);
    let agent = Agent::from_resolved("test", test_prompt())
        .add_tool(fixed_tool("tool_a", json!({"ok": true})))
        .with_session(session.clone())
        .with_journal(journal)
        .with_run_config(RunConfig {
            max_iterations: 3,
            ..Default::default()
        });

    let run = agent
        .run_with(&providers, Some(SessionId::new("s1")), "hello")
        .await
        .expect("run ok");

    assert_eq!(run.iterations, 2);
    assert_eq!(session.recent_call_count(), 1);
}

#[tokio::test]
async fn session_is_not_called_without_session_id() {
    let session = Arc::new(RecordingSession::new());
    let journal = Arc::new(RecordingJournal::new());
    let providers = registry(RecordingProvider::new(vec![openai_text_response("done")]));
    let agent = Agent::from_resolved("test", test_prompt())
        .with_session(session.clone())
        .with_journal(journal);

    let run = agent
        .run_with(&providers, None, "hello")
        .await
        .expect("run ok");

    assert_eq!(run.finish_reason, FinishReason::ModelStopped);
    assert_eq!(session.recent_call_count(), 0);
    assert_eq!(session.append_count(), 0);
}

#[tokio::test]
async fn session_recent_limit_defaults_to_50_and_honors_config() {
    let default_session = Arc::new(RecordingSession::new());
    let default_agent = Agent::from_resolved("default", test_prompt())
        .with_session(default_session.clone())
        .with_journal(Arc::new(RecordingJournal::new()));
    let default_providers = registry(RecordingProvider::new(vec![openai_text_response("done")]));

    default_agent
        .run_with(&default_providers, Some(SessionId::new("default")), "hello")
        .await
        .expect("default run ok");

    let configured_session = Arc::new(RecordingSession::new());
    let configured_agent = Agent::from_resolved("configured", test_prompt())
        .with_session(configured_session.clone())
        .with_journal(Arc::new(RecordingJournal::new()))
        .with_run_config(RunConfig {
            session_recent_limit: Some(7),
            ..Default::default()
        });
    let configured_providers = registry(RecordingProvider::new(vec![openai_text_response("done")]));

    configured_agent
        .run_with(
            &configured_providers,
            Some(SessionId::new("configured")),
            "hello",
        )
        .await
        .expect("configured run ok");

    assert_eq!(default_session.recent_limits(), vec![50]);
    assert_eq!(configured_session.recent_limits(), vec![7]);
}

#[tokio::test]
async fn recent_turns_seed_conversation_before_new_user_input() {
    let session = Arc::new(RecordingSession::new().seed_recent(vec![
        SessionTurn {
            role: Role::User,
            content: "first question".to_owned(),
            call_id: None,
            media: Vec::new(),
            failed: false,
            exchange: None,
            compaction: None,
        },
        SessionTurn {
            role: Role::Assistant,
            content: "first answer".to_owned(),
            call_id: None,
            media: Vec::new(),
            failed: false,
            exchange: None,
            compaction: None,
        },
    ]));
    let providers = registry(RecordingProvider::new(vec![openai_text_response(
        "second answer",
    )]));
    let agent = Agent::from_resolved("test", test_prompt())
        .with_session(session)
        .with_journal(Arc::new(RecordingJournal::new()));

    let run = agent
        .run_with(&providers, Some(SessionId::new("s1")), "second question")
        .await
        .expect("run ok");

    let turns = run.conversation.turns();
    assert_eq!(turns.len(), 4);
    assert!(matches!(&turns[0], ConversationTurn::User { content } if content == "first question"));
    assert!(matches!(&turns[1], ConversationTurn::Assistant { .. }));
    assert!(
        matches!(&turns[2], ConversationTurn::User { content } if content == "second question")
    );
    assert!(matches!(&turns[3], ConversationTurn::Assistant { .. }));
}

#[tokio::test]
async fn user_turn_appends_after_recent_and_before_model_work() {
    let session = Arc::new(RecordingSession::new());
    let providers = registry(RecordingProvider::new(vec![openai_text_response("done")]));
    let agent = Agent::from_resolved("test", test_prompt())
        .with_session(session.clone())
        .with_journal(Arc::new(RecordingJournal::new()));

    agent
        .run_with(&providers, Some(SessionId::new("s1")), "hello")
        .await
        .expect("run ok");

    let operations = session.operations();
    assert!(matches!(operations.first(), Some(SessionOperation::Recent)));
    assert!(matches!(
        operations.get(1),
        Some(SessionOperation::Append(turn))
            if turn.role == Role::User && turn.content == "hello" && turn.call_id.is_none()
    ));
}

#[tokio::test]
async fn assistant_turn_appends_after_each_successful_provider_response() {
    let session = Arc::new(RecordingSession::new());
    let provider = RecordingProvider::new(vec![
        openai_tool_call_response(vec![tool_call("c1", "tool_a", json!({}))]),
        openai_text_response("done"),
    ]);
    let providers = registry(provider);
    let agent = Agent::from_resolved("test", test_prompt())
        .add_tool(fixed_tool("tool_a", json!({"ok": true})))
        .with_session(session.clone())
        .with_journal(Arc::new(RecordingJournal::new()))
        .with_run_config(RunConfig {
            max_iterations: 3,
            ..Default::default()
        });

    agent
        .run_with(&providers, Some(SessionId::new("s1")), "hello")
        .await
        .expect("run ok");

    let assistant_turns: Vec<_> = session
        .appends()
        .into_iter()
        .filter(|turn| turn.role == Role::Assistant)
        .collect();
    assert_eq!(assistant_turns.len(), 2);
    assert_eq!(assistant_turns[0].content, "");
    assert_eq!(assistant_turns[1].content, "done");
}

/// A tool-calling turn joins the session as one turn holding the assistant
/// message and the result of every call in call order, the failed call
/// included: a provider refuses a call left without its result, and one
/// append cannot store half of the exchange.
///
/// # Panics
/// Panics when the run fails, the exchange is split across appends, or a
/// call is stored without its result.
#[tokio::test]
async fn a_tool_exchange_appends_as_one_turn_with_every_result() {
    let session = Arc::new(RecordingSession::new());
    let provider = RecordingProvider::new(vec![
        openai_tool_call_response(vec![
            tool_call("c1", "tool_ok", json!({"a": 1})),
            tool_call("c2", "tool_fail", json!({"b": 2})),
        ]),
        openai_text_response("done"),
    ]);
    let providers = registry(provider);
    let agent = Agent::from_resolved("test", test_prompt())
        .add_tool(fixed_tool("tool_ok", json!({"ok": true})))
        .add_tool(Arc::new(FailingTool))
        .with_session(session.clone())
        .with_journal(Arc::new(RecordingJournal::new()))
        .with_run_config(RunConfig {
            max_iterations: 3,
            tool_concurrency_cap: Some(2),
            ..Default::default()
        });

    agent
        .run_with(&providers, Some(SessionId::new("s1")), "hello")
        .await
        .expect("run ok");

    let appends = session.appends();
    assert!(
        appends.iter().all(|turn| turn.role != Role::Tool),
        "no result is appended apart from its call: {appends:?}"
    );
    let exchanges: Vec<_> = appends
        .iter()
        .filter_map(|turn| turn.exchange.as_ref().map(|exchange| (turn.role, exchange)))
        .collect();
    assert_eq!(exchanges.len(), 1, "{appends:?}");
    let (role, exchange) = exchanges[0];
    assert_eq!(role, Role::Assistant);
    let answered: Vec<_> = exchange
        .results
        .iter()
        .map(|turn| (turn.role, turn.call_id.as_deref()))
        .collect();
    assert_eq!(
        answered,
        [(Role::Tool, Some("c1")), (Role::Tool, Some("c2"))]
    );
    assert!(
        exchange.results[1].content.contains("test failure"),
        "the failed call keeps its error: {exchange:?}"
    );
}

#[tokio::test]
async fn session_recent_failure_propagates_and_journals_agent_error() {
    let session = Arc::new(RecordingSession::new().fail_recent());
    let journal = Arc::new(RecordingJournal::new());
    let providers = registry(RecordingProvider::new(vec![openai_text_response("unused")]));
    let agent = Agent::from_resolved("test", test_prompt())
        .with_session(session)
        .with_journal(journal.clone());

    let error = agent
        .run_with(&providers, Some(SessionId::new("s1")), "hello")
        .await
        .expect_err("recent failure should propagate");

    assert!(matches!(error, AgentError::SessionRecentFailed { .. }));
    assert_eq!(error.code(), "SKALD_SESSION_500_RECENT");
    assert!(matches!(
        journal.events().last(),
        Some(JournalEvent::AgentError { code, .. }) if code == "SKALD_SESSION_500_RECENT"
    ));
}

#[tokio::test]
async fn session_append_failure_propagates_and_journals_agent_error() {
    let session = Arc::new(RecordingSession::new().fail_on_append(2));
    let journal = Arc::new(RecordingJournal::new());
    let providers = registry(RecordingProvider::new(vec![openai_text_response("done")]));
    let agent = Agent::from_resolved("test", test_prompt())
        .with_session(session)
        .with_journal(journal.clone());

    let error = agent
        .run_with(&providers, Some(SessionId::new("s1")), "hello")
        .await
        .expect_err("append failure should propagate");

    assert!(matches!(error, AgentError::SessionAppendFailed { .. }));
    assert_eq!(error.code(), "SKALD_SESSION_500_APPEND");
    assert!(matches!(
        journal.events().last(),
        Some(JournalEvent::AgentError { code, .. }) if code == "SKALD_SESSION_500_APPEND"
    ));
}

#[tokio::test]
async fn journal_records_exactly_one_start_and_finish_on_success() {
    let journal = Arc::new(RecordingJournal::new());
    let providers = registry(RecordingProvider::new(vec![openai_text_response("done")]));
    let agent = Agent::from_resolved("test", test_prompt()).with_journal(journal.clone());

    agent
        .run_with(&providers, None, "hello")
        .await
        .expect("run ok");

    let events = journal.events();
    assert!(matches!(
        events.first(),
        Some(JournalEvent::AgentStart { .. })
    ));
    assert!(matches!(
        events.last(),
        Some(JournalEvent::AgentFinish { .. })
    ));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, JournalEvent::AgentStart { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, JournalEvent::AgentFinish { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn provider_error_journals_synthetic_model_result_then_agent_error() {
    let journal = Arc::new(RecordingJournal::new());
    let providers = registry(RecordingProvider::new(Vec::new()));
    let agent = Agent::from_resolved("test", test_prompt()).with_journal(journal.clone());

    let error = agent
        .run_with(&providers, None, "hello")
        .await
        .expect_err("empty provider queue should fail");

    assert_eq!(error.code(), "SKALD_AGENT_502_PROVIDER");
    let events = journal.events();
    assert!(matches!(events[0], JournalEvent::AgentStart { .. }));
    assert!(matches!(events[1], JournalEvent::Iteration { index: 0 }));
    assert!(matches!(
        events[2],
        JournalEvent::ContextAccounted { iteration: 0, .. }
    ));
    assert!(matches!(events[3], JournalEvent::ModelCall { .. }));
    assert!(matches!(
        events[4],
        JournalEvent::ModelResult {
            synthetic: true,
            ..
        }
    ));
    assert!(matches!(
        events[5],
        JournalEvent::AgentError { ref code, .. } if code == "SKALD_AGENT_502_PROVIDER"
    ));
}

#[tokio::test]
async fn before_model_abort_journals_synthetic_model_result_then_agent_finish() {
    let journal = Arc::new(RecordingJournal::new());
    let providers = registry(RecordingProvider::new(vec![openai_text_response("unused")]));
    let agent = Agent::from_resolved("test", test_prompt())
        .before_model(Arc::new(|_ctx, _request| {
            CallbackOutcome::Abort(WyrdError::AgentCallbackAborted {
                message: "test abort".to_owned(),
                details: serde_json::json!({}),
            })
        }))
        .with_journal(journal.clone());

    let run = agent
        .run_with(&providers, None, "hello")
        .await
        .expect("run ok");

    assert_eq!(run.finish_reason, FinishReason::CallbackAborted);
    let events = journal.events();
    assert!(matches!(events[0], JournalEvent::AgentStart { .. }));
    assert!(matches!(events[1], JournalEvent::Iteration { index: 0 }));
    assert!(matches!(events[2], JournalEvent::ModelCall { .. }));
    assert!(matches!(
        events[3],
        JournalEvent::ModelResult {
            synthetic: true,
            ref finish_reason,
            ..
        } if finish_reason == "callback_aborted"
    ));
    assert!(matches!(events[4], JournalEvent::AgentFinish { .. }));
}

/// A failed tool result hands the model the failure's code, message, and
/// agent-safe details, so it can repair the call; a plain failure has none.
///
/// # Panics
/// Panics when the run fails or a result lacks its failure envelope.
#[tokio::test]
async fn failed_tool_results_carry_safe_details() {
    let providers = registry(RecordingProvider::new(vec![
        openai_tool_call_response(vec![
            tool_call("c1", "tool_refuse", json!({})),
            tool_call("c2", "tool_fail", json!({})),
        ]),
        openai_text_response("done"),
    ]));
    let agent = Agent::from_resolved("test", test_prompt())
        .add_tool(Arc::new(RefusingTool))
        .add_tool(Arc::new(FailingTool))
        .with_run_config(RunConfig {
            max_iterations: 3,
            ..Default::default()
        });

    let run = agent
        .run_with(&providers, None, "hello")
        .await
        .expect("run ok");

    let results: Vec<_> = run
        .conversation
        .turns()
        .iter()
        .filter_map(|turn| match turn {
            ConversationTurn::ToolResult { ok, content, .. } => Some((*ok, content.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        results[0],
        (
            false,
            json!({
                "code": "WYRD_SPEC_400_VALIDATION",
                "error": "tool invocation failed with structured metadata: path: /etc is not under /inputs or /work",
                "details": {"rule": "workspace_path", "field": "path"},
            })
        )
    );
    assert_eq!(results[1].1["code"], "SKALD_TOOL_500_CALL");
    assert!(results[1].1.get("details").is_none(), "{:?}", results[1]);
}

#[tokio::test]
async fn tool_results_are_journaled_and_conversation_order_is_deterministic() {
    let journal = Arc::new(RecordingJournal::new());
    let calls = (0..5)
        .map(|index| tool_call(format!("c{index}"), "sleeper", json!({ "i": index })))
        .collect();
    let providers = registry(RecordingProvider::new(vec![
        openai_tool_call_response(calls),
        openai_text_response("done"),
    ]));
    let agent = Agent::from_resolved("test", test_prompt())
        .add_tool(Arc::new(SleeperTool { max: 5 }))
        .with_journal(journal.clone())
        .with_run_config(RunConfig {
            max_iterations: 3,
            tool_concurrency_cap: Some(5),
            ..Default::default()
        });

    let run = agent
        .run_with(&providers, None, "hello")
        .await
        .expect("run ok");

    let tool_result_ids: Vec<_> = run
        .conversation
        .turns()
        .iter()
        .filter_map(|turn| match turn {
            ConversationTurn::ToolResult { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_result_ids, vec!["c0", "c1", "c2", "c3", "c4"]);

    let events = journal.events();
    let tool_call_count = events
        .iter()
        .filter(|event| matches!(event, JournalEvent::ToolCall { .. }))
        .count();
    let tool_result_count = events
        .iter()
        .filter(|event| matches!(event, JournalEvent::ToolResult { ok: true, .. }))
        .count();
    assert_eq!(tool_call_count, 5);
    assert_eq!(tool_result_count, 5);
}

/// A tool that returns cells with a chart image.
struct ChartTool;

#[async_trait]
impl AgentTool for ChartTool {
    /// Tool name the scripted call targets.
    fn name(&self) -> &'static str {
        "chart"
    }

    /// Fixed description.
    fn description(&self) -> &'static str {
        "returns cells and their chart"
    }

    /// Accepts any object.
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    /// Any output.
    fn output_schema(&self) -> Value {
        json!({})
    }

    /// The cells alone, for a caller that takes no media.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Ok(json!({"cells": [[1, 2]]}))
    }

    /// The cells with their chart image.
    async fn invoke_content(
        &self,
        _call_id: &str,
        args: Value,
    ) -> Result<skald_tool::ToolOutput, ToolError> {
        Ok(skald_tool::ToolOutput {
            value: self.invoke(args).await?,
            media: vec![skald_spec::MediaRef::image_base64(
                "image/png",
                "iVBORw0KGgo=",
            )],
        })
    }
}

/// A tool's image stays typed media in the conversation, the journal and
/// the session, and a later run of the same session replays it with its
/// call: the continued provider request holds the assistant message that
/// made the calls, then one result for each call, the failed one included,
/// then the image as image content naming its call.
///
/// # Panics
/// Panics when a run fails, the image is missing or altered anywhere, or the
/// continued request holds a result without its call or a call without its
/// result.
#[tokio::test]
async fn tool_media_survives_conversation_journal_and_session_continuation() {
    let image = vec![skald_spec::MediaRef::image_base64(
        "image/png",
        "iVBORw0KGgo=",
    )];
    let journal = Arc::new(RecordingJournal::new());
    let session = Arc::new(RecordingSession::new());
    let session_id = SessionId::new("media");
    let agent = |responses| {
        let provider = RecordingProvider::new(responses);
        (
            provider.clone(),
            registry(provider),
            Agent::from_resolved("test", test_prompt())
                .add_tool(Arc::new(ChartTool))
                .add_tool(Arc::new(FailingTool))
                .with_journal(journal.clone())
                .with_session(session.clone()),
        )
    };
    let media_of = |turns: &[ConversationTurn]| -> Vec<_> {
        turns
            .iter()
            .filter_map(|turn| match turn {
                ConversationTurn::ToolResult { call_id, media, .. } => {
                    Some((call_id.clone(), media.clone()))
                }
                _ => None,
            })
            .collect()
    };

    let (_, providers, first) = agent(vec![
        openai_tool_call_response(vec![
            tool_call("c1", "chart", json!({})),
            tool_call("c2", "tool_fail", json!({})),
        ]),
        openai_text_response("done"),
    ]);
    let run = first
        .run_with(&providers, Some(session_id.clone()), "hello")
        .await
        .expect("run ok");
    assert_eq!(
        media_of(run.conversation.turns()),
        [
            ("c1".to_owned(), image.clone()),
            ("c2".to_owned(), Vec::new())
        ]
    );
    assert!(
        journal.events().iter().any(|event| matches!(
            event,
            JournalEvent::ToolResult { call_id, media, output, .. }
                if call_id == "c1" && *media == image && *output == json!({"cells": [[1, 2]]})
        )),
        "{:?}",
        journal.events()
    );

    let (provider, providers, second) = agent(vec![openai_text_response("again")]);
    let run = second
        .run_with(&providers, Some(session_id), "and now?")
        .await
        .expect("run ok");
    assert_eq!(
        media_of(run.conversation.turns()),
        [("c1".to_owned(), image), ("c2".to_owned(), Vec::new())],
        "the continuation replays the image with its call"
    );
    let messages = provider.last_messages();
    let calls = messages
        .iter()
        .position(|message| message["tool_calls"].is_array())
        .unwrap_or_else(|| {
            panic!("the continued request keeps the assistant's calls: {messages:?}")
        });
    assert_eq!(messages[calls]["role"], "assistant");
    assert_eq!(
        (
            &messages[calls]["tool_calls"][0]["id"],
            &messages[calls]["tool_calls"][1]["id"]
        ),
        (&json!("c1"), &json!("c2"))
    );
    let chart = &messages[calls + 1];
    assert_eq!(
        (&chart["role"], &chart["tool_call_id"]),
        (&json!("tool"), &json!("c1"))
    );
    assert!(chart["content"].to_string().contains("cells"), "{chart}");
    let failed = &messages[calls + 2];
    assert_eq!(
        (&failed["role"], &failed["tool_call_id"]),
        (&json!("tool"), &json!("c2"))
    );
    assert!(
        failed["content"].to_string().contains("test failure"),
        "{failed}"
    );
    let media = &messages[calls + 3];
    assert_eq!(media["role"], "user");
    assert!(
        media["content"].to_string().contains("c1")
            && media["content"]
                .to_string()
                .contains("data:image/png;base64,iVBORw0KGgo="),
        "the image follows the results as image content naming its call: {media}"
    );
    assert_eq!(
        messages
            .iter()
            .filter(|message| message["role"] == "tool")
            .count(),
        2,
        "no result is replayed without its call: {messages:?}"
    );
}

/// A continued Anthropic session replays a turn's tool results as they
/// ended.
///
/// One turn calls a tool that returns cells with an image and a tool that
/// fails. The stored exchange keeps which result failed, and the request
/// the continuation sends keeps both calls in one assistant message, each
/// result under its call id with `is_error` false for the success and true
/// for the failure, the success's cells and image, and the failure's error
/// text.
///
/// # Panics
/// Panics when the Anthropic prompt does not build, when either run fails,
/// when the continuation sends no Anthropic request, or when an assertion
/// above does not hold.
#[tokio::test]
async fn a_failed_tool_result_stays_failed_in_a_continued_anthropic_request() {
    let session = Arc::new(RecordingSession::new());
    let session_id = SessionId::new("failed");
    let agent = |responses| {
        let provider = RecordingProvider::new(responses).named(ProviderName::Anthropic);
        let prompt = anthropic(
            "claude-test",
            AnthropicOptions {
                messages: vec!["Chart it.".into()],
                ..AnthropicOptions::default()
            },
        )
        .expect("anthropic prompt builds");
        (
            provider.clone(),
            registry(provider),
            Agent::from_resolved("test", Arc::new(prompt))
                .add_tool(Arc::new(ChartTool))
                .add_tool(Arc::new(FailingTool))
                .with_journal(Arc::new(RecordingJournal::new()))
                .with_session(session.clone()),
        )
    };
    let outcomes = |turns: &[ConversationTurn]| -> Vec<_> {
        turns
            .iter()
            .filter_map(|turn| match turn {
                ConversationTurn::ToolResult { call_id, ok, .. } => Some((call_id.clone(), *ok)),
                _ => None,
            })
            .collect()
    };
    let expected = [("c1".to_owned(), true), ("c2".to_owned(), false)];

    let (_, providers, first) = agent(vec![
        anthropic_response(vec![tool_use("c1", "chart"), tool_use("c2", "tool_fail")]),
        anthropic_response(vec![text_block("done")]),
    ]);
    let run = first
        .run_with(&providers, Some(session_id.clone()), "hello")
        .await
        .expect("run ok");
    assert_eq!(outcomes(run.conversation.turns()), expected);
    let stored: Vec<_> = session
        .appends()
        .iter()
        .filter_map(|turn| turn.exchange.as_ref())
        .flat_map(|exchange| &exchange.results)
        .map(|result| (result.call_id.clone(), result.failed))
        .collect();
    assert_eq!(
        stored,
        [
            (Some("c1".to_owned()), false),
            (Some("c2".to_owned()), true)
        ],
        "one stored exchange keeps whether each result failed"
    );

    let (provider, providers, second) = agent(vec![anthropic_response(vec![text_block("again")])]);
    let run = second
        .run_with(&providers, Some(session_id), "and now?")
        .await
        .expect("run ok");
    let messages = provider.last_messages();
    let blocks = |kind: &str| -> Vec<(usize, Value)> {
        messages
            .iter()
            .enumerate()
            .flat_map(|(at, message)| {
                message["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|block| block["type"] == kind)
                    .map(move |block| (at, block.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    let calls = blocks("tool_use");
    assert_eq!(
        calls
            .iter()
            .map(|(at, call)| (*at, call["id"].as_str()))
            .collect::<Vec<_>>(),
        [(calls[0].0, Some("c1")), (calls[0].0, Some("c2"))],
        "one assistant message keeps both calls: {messages:?}"
    );
    assert_eq!(messages[calls[0].0]["role"], "assistant");
    let results = blocks("tool_result");
    assert_eq!(
        results
            .iter()
            .map(|(_, result)| (result["tool_use_id"].as_str(), result["is_error"].as_bool()))
            .collect::<Vec<_>>(),
        [(Some("c1"), Some(false)), (Some("c2"), Some(true))],
        "each result keeps its call and whether it failed: {messages:?}"
    );
    assert!(
        results.iter().all(|(at, _)| *at > calls[0].0),
        "the results follow their calls: {messages:?}"
    );
    let chart = results[0].1["content"].to_string();
    assert!(
        chart.contains("cells") && chart.contains("iVBORw0KGgo="),
        "the successful result keeps its content and image: {chart}"
    );
    assert!(
        results[1].1["content"].to_string().contains("test failure"),
        "the failed result keeps its error: {}",
        results[1].1
    );
    assert_eq!(
        outcomes(run.conversation.turns()),
        expected,
        "the continuation replays each result as it ended"
    );
}

/// A tool double named `name` that counts its invocations and answers
/// `output`, with `media` when the caller takes content.
struct Counted {
    /// Tool name the scripted calls target.
    name: &'static str,
    /// Fixed answer.
    output: Value,
    /// Media returned beside `output`.
    media: Vec<skald_spec::MediaRef>,
    /// Invocations so far, shared with the test.
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl AgentTool for Counted {
    /// Tool name the scripted calls target.
    fn name(&self) -> &str {
        self.name
    }

    /// Fixed description.
    fn description(&self) -> &'static str {
        "counted test tool"
    }

    /// Accepts any object.
    fn input_schema(&self) -> Value {
        json!({ "type": "object" })
    }

    /// Any output.
    fn output_schema(&self) -> Value {
        json!({})
    }

    /// Count the call and answer `output`.
    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(self.output.clone())
    }

    /// Count the call and answer `output` with `media`.
    async fn invoke_content(
        &self,
        _call_id: &str,
        args: Value,
    ) -> Result<skald_tool::ToolOutput, ToolError> {
        Ok(skald_tool::ToolOutput {
            value: self.invoke(args).await?,
            media: self.media.clone(),
        })
    }
}

/// A continuation whose history lost an inspected tool schema finds it
/// again through the discovery control, while the earlier invocation keeps
/// its call, result and image and its effect never runs again.
///
/// The first run describes a tool through `wyrd_describe_tool`, then
/// invokes it through `wyrd_tool`. The continuation is seeded with that
/// history minus the describe exchange, as a compacted session would keep
/// it. Its request carries the invocation's call and result whole with the
/// image and nothing of the dropped exchange; the model describes the tool
/// again and receives the same schema; the invoked tool ran exactly once.
///
/// # Panics
/// Panics when a run fails or an assertion above does not hold.
#[tokio::test]
async fn a_continuation_rediscovers_a_lost_schema_without_replaying_effects() {
    let image = vec![skald_spec::MediaRef::image_base64(
        "image/png",
        "iVBORw0KGgo=",
    )];
    let schema = json!({"tool": "charts.render", "input_schema": {"type": "object"}});
    let described = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let invoked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let session_id = SessionId::new("compacted");
    let agent = |responses, session: Arc<RecordingSession>| {
        let provider = RecordingProvider::new(responses);
        (
            provider.clone(),
            registry(provider),
            Agent::from_resolved("test", test_prompt())
                .add_tool(Arc::new(Counted {
                    name: "wyrd_describe_tool",
                    output: schema.clone(),
                    media: Vec::new(),
                    calls: described.clone(),
                }))
                .add_tool(Arc::new(Counted {
                    name: "wyrd_tool",
                    output: json!({"cells": [[1, 2]]}),
                    media: image.clone(),
                    calls: invoked.clone(),
                }))
                .with_journal(Arc::new(RecordingJournal::new()))
                .with_session(session),
        )
    };
    let describe = |id: &str| tool_call(id, "wyrd_describe_tool", json!({"tool": "charts.render"}));

    let first_session = Arc::new(RecordingSession::new());
    let (_, providers, first) = agent(
        vec![
            openai_tool_call_response(vec![describe("c1")]),
            openai_tool_call_response(vec![tool_call(
                "c2",
                "wyrd_tool",
                json!({"tool": "charts.render", "arguments": {}}),
            )]),
            openai_text_response("done"),
        ],
        first_session.clone(),
    );
    first
        .run_with(&providers, Some(session_id.clone()), "chart it")
        .await
        .expect("run ok");

    let compacted: Vec<SessionTurn> = first_session
        .appends()
        .into_iter()
        .filter(|turn| {
            !turn.exchange.as_ref().is_some_and(|exchange| {
                exchange
                    .results
                    .iter()
                    .any(|result| result.call_id.as_deref() == Some("c1"))
            })
        })
        .collect();
    assert_eq!(
        compacted.len() + 1,
        first_session.append_count(),
        "only the describe exchange is dropped"
    );
    let (provider, providers, second) = agent(
        vec![
            openai_tool_call_response(vec![describe("c3")]),
            openai_text_response("again"),
        ],
        Arc::new(RecordingSession::new().seed_recent(compacted)),
    );
    let run = second
        .run_with(&providers, Some(session_id), "and now?")
        .await
        .expect("run ok");

    let messages = provider.last_messages();
    let ids: Vec<&str> = messages
        .iter()
        .filter_map(|message| message["tool_call_id"].as_str())
        .collect();
    assert_eq!(
        ids,
        ["c2", "c3"],
        "the kept invocation and the rediscovery: {messages:?}"
    );
    assert!(
        messages.iter().any(|message| message["role"] == "user"
            && message["content"].to_string().contains("c2")
            && message["content"]
                .to_string()
                .contains("data:image/png;base64,iVBORw0KGgo=")),
        "the kept invocation's image follows its result: {messages:?}"
    );
    let rediscovered = messages
        .iter()
        .find(|message| message["tool_call_id"] == "c3")
        .expect("the rediscovery result is sent");
    assert!(
        rediscovered["content"]
            .to_string()
            .contains("charts.render"),
        "{rediscovered}"
    );
    let results: Vec<(String, Value)> = run
        .conversation
        .turns()
        .iter()
        .filter_map(|turn| match turn {
            ConversationTurn::ToolResult {
                call_id, content, ..
            } => Some((call_id.clone(), content.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        results.last(),
        Some(&("c3".to_owned(), schema.clone())),
        "the rediscovered schema is the one first inspected"
    );
    assert_eq!(
        (
            described.load(std::sync::atomic::Ordering::SeqCst),
            invoked.load(std::sync::atomic::Ordering::SeqCst)
        ),
        (2, 1),
        "the schema is described again; the completed invocation never reruns"
    );
}

#[tokio::test]
async fn same_session_id_round_trips_history_across_runs() {
    let session = Arc::new(RecordingSession::new());
    let agent = Agent::from_resolved("test", test_prompt())
        .with_session(session.clone())
        .with_journal(Arc::new(RecordingJournal::new()));
    let session_id = SessionId::new("hitl");

    let first_providers = registry(RecordingProvider::new(vec![openai_text_response(
        "what color?",
    )]));
    let first = agent
        .run_with(&first_providers, Some(session_id.clone()), "hello")
        .await
        .expect("first run ok");
    assert_eq!(first.finish_reason, FinishReason::ModelStopped);

    let second_providers = registry(RecordingProvider::new(vec![openai_text_response(
        "blue ok",
    )]));
    let second = agent
        .run_with(&second_providers, Some(session_id), "blue")
        .await
        .expect("second run ok");

    let turns = second.conversation.turns();
    assert_eq!(turns.len(), 4);
    assert!(matches!(&turns[0], ConversationTurn::User { content } if content == "hello"));
    assert!(matches!(&turns[1], ConversationTurn::Assistant { .. }));
    assert!(matches!(&turns[2], ConversationTurn::User { content } if content == "blue"));
    assert!(matches!(&turns[3], ConversationTurn::Assistant { .. }));
    assert_eq!(session.recent_call_count(), 2);
}

#[derive(Debug, Clone, PartialEq)]
enum SessionOperation {
    Recent,
    Append(SessionTurn),
}

#[derive(Default)]
struct SessionRecording {
    recent_calls: usize,
    recent_limits: Vec<usize>,
    appends: Vec<SessionTurn>,
    seed: Option<Vec<SessionTurn>>,
    fail_recent: bool,
    fail_on_append: Option<usize>,
    operations: Vec<SessionOperation>,
}

#[derive(Clone, Default)]
struct RecordingSession {
    inner: Arc<Mutex<SessionRecording>>,
}

impl RecordingSession {
    fn new() -> Self {
        Self::default()
    }

    fn seed_recent(self, turns: Vec<SessionTurn>) -> Self {
        self.with_inner(|inner| inner.seed = Some(turns));
        self
    }

    fn fail_recent(self) -> Self {
        self.with_inner(|inner| inner.fail_recent = true);
        self
    }

    fn fail_on_append(self, nth: usize) -> Self {
        self.with_inner(|inner| inner.fail_on_append = Some(nth));
        self
    }

    fn recent_call_count(&self) -> usize {
        self.inner().recent_calls
    }

    fn recent_limits(&self) -> Vec<usize> {
        self.inner().recent_limits.clone()
    }

    fn append_count(&self) -> usize {
        self.inner().appends.len()
    }

    fn appends(&self) -> Vec<SessionTurn> {
        self.inner().appends.clone()
    }

    fn operations(&self) -> Vec<SessionOperation> {
        self.inner().operations.clone()
    }

    fn with_inner(&self, update: impl FnOnce(&mut SessionRecording)) {
        match self.inner.lock() {
            Ok(mut guard) => update(&mut guard),
            Err(poisoned) => update(&mut poisoned.into_inner()),
        }
    }

    fn inner(&self) -> MutexGuard<'_, SessionRecording> {
        match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

#[async_trait]
impl SessionMemory for RecordingSession {
    async fn recent(
        &self,
        _session_id: &SessionId,
        limit: usize,
    ) -> Result<Vec<SessionTurn>, SessionError> {
        let mut inner = self.inner();
        inner.recent_calls += 1;
        inner.recent_limits.push(limit);
        inner.operations.push(SessionOperation::Recent);
        if inner.fail_recent {
            return Err(SessionError::RecentFailed("test recent failure".to_owned()));
        }
        Ok(inner.seed.clone().unwrap_or_else(|| inner.appends.clone()))
    }

    async fn append(&self, _session_id: &SessionId, turn: SessionTurn) -> Result<(), SessionError> {
        let mut inner = self.inner();
        let next = inner.appends.len() + 1;
        if Some(next) == inner.fail_on_append {
            return Err(SessionError::AppendFailed(format!(
                "test append failure #{next}"
            )));
        }
        inner
            .operations
            .push(SessionOperation::Append(turn.clone()));
        inner.appends.push(turn);
        Ok(())
    }
}

/// A journal keeping every appended event in memory; clones share it, so a
/// test keeps one clone while the Agent appends through another.
#[derive(Clone, Default)]
pub(crate) struct RecordingJournal {
    /// Appended events in order; a poisoned lock is recovered, not fatal.
    events: Arc<Mutex<Vec<JournalEvent>>>,
}

impl RecordingJournal {
    /// An empty journal.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A snapshot of every event appended so far, in order.
    pub(crate) fn events(&self) -> Vec<JournalEvent> {
        match self.events.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

#[async_trait]
impl Journal for RecordingJournal {
    async fn append(&self, event: JournalEvent) -> Result<(), JournalError> {
        match self.events.lock() {
            Ok(mut guard) => guard.push(event),
            Err(poisoned) => poisoned.into_inner().push(event),
        }
        Ok(())
    }
}

#[derive(Clone)]
struct RecordingProvider {
    responses: Arc<Mutex<VecDeque<ProviderResponse>>>,
    /// Every request sent, in order.
    requests: Arc<Mutex<Vec<ProviderRequest>>>,
    /// The provider this one answers as.
    name: ProviderName,
}

impl RecordingProvider {
    /// A provider that answers as OpenAI with `responses` in order, one per
    /// request, and has recorded no request yet.
    fn new(responses: Vec<ProviderResponse>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(responses.into())),
            requests: Arc::default(),
            name: ProviderName::OpenAi,
        }
    }

    /// This provider answering as `name` instead of OpenAI.
    fn named(mut self, name: ProviderName) -> Self {
        self.name = name;
        self
    }

    /// The messages of the last request sent, as the provider's own JSON.
    ///
    /// # Panics
    /// Panics when no request was sent, when the last one is neither an
    /// OpenAI Chat nor an Anthropic request, when a message does not
    /// serialize, or when the request lock is poisoned.
    fn last_messages(&self) -> Vec<Value> {
        let requests = self.requests.lock().expect("requests");
        match requests.last() {
            Some(ProviderRequest::OpenAiChatCompletion(request)) => request
                .messages
                .iter()
                .map(|message| serde_json::to_value(message).expect("message serializes"))
                .collect(),
            Some(ProviderRequest::AnthropicMessage(request)) => request
                .messages
                .iter()
                .map(|message| serde_json::to_value(message).expect("message serializes"))
                .collect(),
            other => panic!("no OpenAI Chat or Anthropic request was sent: {other:?}"),
        }
    }

    fn responses(&self) -> MutexGuard<'_, VecDeque<ProviderResponse>> {
        match self.responses.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

#[async_trait]
impl Provider for RecordingProvider {
    /// Records `request`, then answers with the next queued response.
    ///
    /// # Errors
    /// Returns a bad-request [`ProviderError`] when every queued response
    /// has been used; the request is recorded all the same.
    ///
    /// # Panics
    /// Panics when the request lock is poisoned.
    async fn send(&self, request: &ProviderRequest) -> Result<ProviderResponse, ProviderError> {
        self.requests
            .lock()
            .expect("requests")
            .push(request.clone());
        self.responses()
            .pop_front()
            .ok_or_else(|| ProviderError::bad_request("recording", "response queue is empty"))
    }

    async fn stream(&self, _request: &ProviderRequest) -> Result<ProviderStream, ProviderError> {
        Err(ProviderError::bad_request(
            "recording",
            "recording provider does not stream",
        ))
    }

    /// The provider this fixture answers as: OpenAI unless
    /// [`RecordingProvider::named`] chose another.
    fn name(&self) -> ProviderName {
        self.name.clone()
    }
}

#[derive(Debug)]
struct FixedTool {
    name: String,
    output: Value,
}

#[async_trait]
impl AgentTool for FixedTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &'static str {
        "fixed test tool"
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": true
        })
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Ok(self.output.clone())
    }
}

#[derive(Debug)]
struct FailingTool;

#[async_trait]
impl AgentTool for FailingTool {
    fn name(&self) -> &'static str {
        "tool_fail"
    }

    fn description(&self) -> &'static str {
        "failing test tool"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Err(ToolError::Invocation {
            detail: "test failure".to_owned(),
            cause: None,
        })
    }
}

/// A tool whose call the model can repair: it refuses with a structured
/// error carrying agent-safe details.
#[derive(Debug)]
struct RefusingTool;

#[async_trait]
impl AgentTool for RefusingTool {
    fn name(&self) -> &'static str {
        "tool_refuse"
    }

    fn description(&self) -> &'static str {
        "refusing test tool"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, _args: Value) -> Result<Value, ToolError> {
        Err(ToolError::StructuredInvocation(Box::new(
            StructuredInvocationError {
                code: "WYRD_SPEC_400_VALIDATION".to_owned(),
                status: 400,
                title: "Validation failed".to_owned(),
                detail: "path: /etc is not under /inputs or /work".to_owned(),
                remediation: "Fix the field".to_owned(),
                safe_details: Some(json!({"rule": "workspace_path", "field": "path"})),
            },
        )))
    }
}

#[derive(Debug)]
struct SleeperTool {
    max: u64,
}

#[async_trait]
impl AgentTool for SleeperTool {
    fn name(&self) -> &'static str {
        "sleeper"
    }

    fn description(&self) -> &'static str {
        "sleeps in inverse index order"
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "i": { "type": "integer" } },
            "required": ["i"],
            "additionalProperties": false
        })
    }

    fn output_schema(&self) -> Value {
        json!({})
    }

    async fn invoke(&self, args: Value) -> Result<Value, ToolError> {
        let index = args.get("i").and_then(Value::as_u64).unwrap_or(0);
        let delay = self.max.saturating_sub(index);
        tokio::time::sleep(Duration::from_millis(delay * 10)).await;
        Ok(json!({ "i": index }))
    }
}

fn registry(provider: RecordingProvider) -> ProviderRegistry {
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(provider));
    providers
}

fn fixed_tool(name: &str, output: Value) -> Arc<dyn AgentTool> {
    Arc::new(FixedTool {
        name: name.to_owned(),
        output,
    })
}

/// The resolved OpenAI Chat Prompt with one system message that the session
/// journal tests run.
///
/// # Panics
/// Panics when the static request does not build a Prompt.
fn test_prompt() -> Arc<Prompt> {
    let request = ProviderRequest::OpenAiChatCompletion(OpenAiChatRequest {
        model: "gpt-4o".to_owned(),
        messages: vec![OpenAiChatMessage {
            role: "system".to_owned(),
            content: Some(OpenAiMessageContent::Text("system".to_owned())),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            refusal: None,
            annotations: Vec::new(),
            audio: None,
        }],
        response_format: None,
        stream: None,
        stream_options: None,
        tools: None,
        tool_choice: None,
        parallel_tool_calls: None,
        settings: OpenAiChatSettings::default(),
    });
    Arc::new(Prompt::from_native(
        SpecPrompt::new(request, "gpt-4o").expect("test prompt builds"),
    ))
}

fn openai_text_response(text: &str) -> ProviderResponse {
    ProviderResponse::OpenAiChatCompletion(OpenAiChatResponse {
        id: "resp_text".to_owned(),
        object: "chat.completion".to_owned(),
        created: 0,
        model: "gpt-4o".to_owned(),
        choices: vec![OpenAiChatChoice {
            index: 0,
            message: OpenAiChatMessage {
                role: "assistant".to_owned(),
                content: Some(OpenAiMessageContent::Text(text.to_owned())),
                name: None,
                tool_calls: None,
                tool_call_id: None,
                refusal: None,
                annotations: Vec::new(),
                audio: None,
            },
            finish_reason: Some("stop".to_owned()),
            logprobs: None,
        }],
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    })
}

fn openai_tool_call_response(calls: Vec<OpenAiToolCall>) -> ProviderResponse {
    ProviderResponse::OpenAiChatCompletion(OpenAiChatResponse {
        id: "resp_call".to_owned(),
        object: "chat.completion".to_owned(),
        created: 0,
        model: "gpt-4o".to_owned(),
        choices: vec![OpenAiChatChoice {
            index: 0,
            message: OpenAiChatMessage {
                role: "assistant".to_owned(),
                content: None,
                name: None,
                tool_calls: Some(calls),
                tool_call_id: None,
                refusal: None,
                annotations: Vec::new(),
                audio: None,
            },
            finish_reason: Some("tool_calls".to_owned()),
            logprobs: None,
        }],
        usage: None,
        system_fingerprint: None,
        service_tier: None,
    })
}

/// An Anthropic answer made of `content`: a tool-use stop when it calls a
/// tool, otherwise the end of the turn.
fn anthropic_response(content: Vec<AnthropicContentBlock>) -> ProviderResponse {
    let calls = content
        .iter()
        .any(|block| matches!(block, AnthropicContentBlock::ToolUse { .. }));
    ProviderResponse::AnthropicMessage(AnthropicMessagesResponse {
        id: "msg".to_owned(),
        r#type: "message".to_owned(),
        role: "assistant".to_owned(),
        model: "claude-test".to_owned(),
        content,
        stop_reason: Some(if calls {
            AnthropicStopReason::ToolUse
        } else {
            AnthropicStopReason::EndTurn
        }),
        stop_sequence: None,
        usage: AnthropicUsage::default(),
    })
}

/// An Anthropic call `id` of tool `name` with no arguments.
fn tool_use(id: &str, name: &str) -> AnthropicContentBlock {
    AnthropicContentBlock::ToolUse {
        id: id.to_owned(),
        name: name.to_owned(),
        input: json!({}),
    }
}

/// An Anthropic text block.
fn text_block(text: &str) -> AnthropicContentBlock {
    AnthropicContentBlock::Text {
        text: text.to_owned(),
        cache_control: None,
        citations: None,
    }
}

fn tool_call(id: impl Into<String>, name: impl Into<String>, args: Value) -> OpenAiToolCall {
    OpenAiToolCall {
        id: id.into(),
        kind: "function".to_owned(),
        function: OpenAiToolFunctionCall {
            name: name.into(),
            arguments: args.to_string(),
        },
    }
}
