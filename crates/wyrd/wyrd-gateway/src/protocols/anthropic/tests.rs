//! Chat Completions translation to Anthropic Messages through HTTP dispatch.

use serde_json::json;
use wiremock::MockServer;

use crate::adapter::tests::{
    answer, api_key, attempt, deployment, dispatch, parsed, received, tokens_with,
};
use crate::engine::AttemptResult;
use crate::protocols::IngressDialect;

/// `OpenAI` Chat Completions ingress translates to Anthropic Messages and the
/// answer translates back, including tool calls and cache usage.
#[tokio::test]
async fn openai_chat_translates_to_anthropic_and_back() {
    let server = MockServer::start().await;
    answer(&server, "/v1/messages", "x-api-key", "sk-ant", json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-5",
        "content": [{"type": "text", "text": "Checking."}, {"type": "tool_use", "id": "toolu_1", "name": "weather", "input": {"city": "Oslo"}}],
        "stop_reason": "tool_use", "stop_sequence": null,
        "usage": {"input_tokens": 10, "output_tokens": 4, "cache_read_input_tokens": 2}
    })).await;
    let target = deployment(
        "anthropic/claude-sonnet-5",
        json!("anthropic"),
        api_key("x-api-key"),
    );
    let body = json!({
        "model": "anthropic/claude-sonnet-5", "max_completion_tokens": 256, "temperature": 0.5, "stop": "END", "user": "u1",
        "messages": [
            {"role": "system", "content": "Be brief."},
            {"role": "user", "content": [{"type": "text", "text": "Weather?"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBO"}}]},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Oslo\"}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "sunny"},
            {"role": "user", "content": "And tomorrow?"}
        ],
        "tools": [{"type": "function", "function": {"name": "weather", "parameters": {"type": "object"}}}],
        "tool_choice": "auto", "parallel_tool_calls": false
    });
    let result = attempt(
        &dispatch(&server),
        IngressDialect::OpenAi,
        &target,
        Some("sk-ant"),
        &body,
    )
    .await;
    assert_eq!(
        received(&server).await,
        json!({
            "model": "claude-sonnet-5", "max_tokens": 256, "temperature": 0.5, "stop_sequences": ["END"], "metadata": {"user_id": "u1"},
            "system": "Be brief.",
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Weather?"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBO"}}]},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "call_1", "name": "weather", "input": {"city": "Oslo"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_1", "content": "sunny"}, {"type": "text", "text": "And tomorrow?"}]}
            ],
            "tools": [{"name": "weather", "input_schema": {"type": "object"}}],
            "tool_choice": {"type": "auto", "disable_parallel_tool_use": true}
        })
    );
    let AttemptResult::Completed { body, usage, .. } = result else {
        panic!("translated completion expected, got {result:?}");
    };
    let body = parsed(&body);
    assert_eq!(body["id"], "msg_1");
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["model"], "claude-sonnet-5");
    assert_eq!(
        body["choices"],
        json!([{"index": 0, "finish_reason": "tool_calls", "logprobs": null, "message": {
            "role": "assistant", "content": "Checking.",
            "tool_calls": [{"id": "toolu_1", "type": "function", "function": {"name": "weather", "arguments": "{\"city\":\"Oslo\"}"}}]
        }}])
    );
    assert_eq!(
        body["usage"],
        json!({"prompt_tokens": 12, "completion_tokens": 4, "total_tokens": 16, "prompt_tokens_details": {"audio_tokens": 0, "cached_tokens": 2}, "completion_tokens_details": null})
    );
    assert_eq!(
        usage.normalized,
        Some(tokens_with(12, 4, &[("cache_read_input_tokens", 2)]))
    );
}
