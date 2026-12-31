//! Resolves the tool calls of one model answer to the Agent's attached tools
//! and runs them.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use std::borrow::Cow;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt, stream};
use serde_json::Value;
use skald_runtime::record_error;
use skald_spec::{MediaRef, ProviderResponse, ToolDescriptor};
use skald_tool::AgentTool;
use tracing::{Instrument, Span, field, info_span};

use crate::agent::Agent;
use crate::callbacks::{
    AgentContext, ChainResult, apply_chain_with_panic_catch_tool,
    apply_chain_with_panic_catch_tool_result,
};
use crate::conversation::ConversationTurn;
use crate::error::{AgentError, AgentResult};
use crate::journal::JournalEvent;

/// One function call a model answer makes.
#[derive(Debug, Clone)]
pub(super) struct ToolCall {
    /// Provider call identifier, echoed with the result.
    id: String,
    /// Namespace declaring the called function, or `None` for an ordinary one.
    namespace: Option<String>,
    /// Function name, without its namespace.
    name: String,
    /// Parsed JSON arguments, or the `serde_json` parse error when the model
    /// emitted malformed JSON for this call.
    args: Result<Value, String>,
}

impl ToolCall {
    /// Read the calls of `response` in provider order, keeping each call's
    /// namespace beside its name.
    pub(super) fn from_response(response: &ProviderResponse) -> Vec<Self> {
        response
            .adapter()
            .tool_calls()
            .into_iter()
            .map(|call| Self {
                id: call.id.into_owned(),
                namespace: call.namespace.map(Cow::into_owned),
                name: call.name.into_owned(),
                args: serde_json::from_str(&call.arguments).map_err(|error| error.to_string()),
            })
            .collect()
    }

    /// Find the tool this call names among an Agent's attached `tools`.
    ///
    /// Attached tools are ordinary functions, whose names may contain dots. A
    /// namespaced call therefore matches none of them, whatever they are named.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::ToolNotInAgent`] when the call carries a namespace
    /// or no attached tool has its name.
    fn attached(&self, tools: &[Arc<dyn AgentTool>]) -> AgentResult<Arc<dyn AgentTool>> {
        if let Some(namespace) = &self.namespace {
            return Err(AgentError::ToolNotInAgent {
                name: format!("{} (namespace {namespace})", self.name),
            });
        }
        tools
            .iter()
            .find(|tool| tool.name() == self.name)
            .cloned()
            .ok_or_else(|| AgentError::ToolNotInAgent {
                name: self.name.clone(),
            })
    }
}

impl Agent {
    /// Run `calls`, made by `response`, concurrently up to the configured cap,
    /// each under its own `execute_tool` span, and return their results in call
    /// order.
    ///
    /// Every call is resolved before any tool runs. A tool failure is a result
    /// the model sees, not an error.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::ToolNotInAgent`] for the first call that names no
    /// attached tool, which every namespaced call does, and otherwise, once all
    /// calls have ended, the first callback panic or journal failure.
    pub(super) async fn execute_tools(
        &self,
        ctx: &AgentContext,
        response: &ProviderResponse,
        calls: Vec<ToolCall>,
    ) -> AgentResult<Vec<ConversationTurn>> {
        let resolved = calls
            .into_iter()
            .map(|call| call.attached(&self.tools).map(|tool| (call, tool)))
            .collect::<AgentResult<Vec<_>>>()?;
        let is_gemini = matches!(response, ProviderResponse::GeminiGenerateContent(_));
        let concurrency_cap = self.run_config.tool_concurrency_cap.unwrap_or(8).max(1);
        // Boxed, because a stream of futures borrowing `self` is not provably
        // `Send` through the recursion of a delegated Agent.
        let running: Vec<BoxFuture<'_, AgentResult<(usize, ConversationTurn)>>> = resolved
            .into_iter()
            .enumerate()
            .map(|(idx, (call, tool))| {
                async move {
                    // Opened on first poll, so it never counts the wait for a slot.
                    let span = info_span!(
                        "execute_tool",
                        gen_ai.operation.name = "execute_tool",
                        gen_ai.tool.name = %call.name,
                        gen_ai.tool.call.id = %call.id,
                        error.r#type = field::Empty,
                        otel.status_code = field::Empty,
                    );
                    self.execute_tool(ctx, is_gemini, call, tool.as_ref())
                        .instrument(span)
                        .await
                        .map(|turn| (idx, turn))
                }
                .boxed()
            })
            .collect();
        let mut results = stream::iter(running)
            .buffer_unordered(concurrency_cap)
            .collect::<Vec<AgentResult<(usize, ConversationTurn)>>>()
            .await
            .into_iter()
            .collect::<AgentResult<Vec<_>>>()?;
        results.sort_by_key(|(idx, _)| *idx);
        Ok(results.into_iter().map(|(_, turn)| turn).collect())
    }

    /// Run one `call` of `tool` through the `before_tool` and `after_tool`
    /// callbacks, journaling its redacted arguments and its result.
    ///
    /// Malformed arguments, a tool failure, and a callback abort each become a
    /// failed result for the model. Failures are recorded on the current span.
    ///
    /// # Errors
    ///
    /// Returns a callback panic, and [`AgentError::JournalAppendFailed`] when a
    /// journal append fails.
    async fn execute_tool(
        &self,
        ctx: &AgentContext,
        is_gemini: bool,
        call: ToolCall,
        tool: &dyn AgentTool,
    ) -> AgentResult<ConversationTurn> {
        let ToolCall { id, name, args, .. } = call;
        let decoded = args.and_then(|args| {
            if is_gemini {
                decode_gemini_projected_open_objects(&tool.input_schema(), args)
            } else {
                Ok(args)
            }
        });
        let journaled = decoded.as_ref().map_or_else(
            |_| serde_json::json!({ "_invalid_json": true }),
            |args| redact_tool_args(args.clone()),
        );
        self.append_tool_event(JournalEvent::ToolCall {
            iteration: ctx.iteration,
            call_id: id.clone(),
            tool_name: name.clone(),
            args: journaled,
        })
        .await?;
        let args = match decoded {
            Ok(args) => args,
            Err(detail) => {
                let error = AgentError::InvalidToolArgs { tool: name, detail };
                record_error(&Span::current(), error.code());
                let content = serde_json::json!({
                    "code": error.code(),
                    "error": format!(
                        "{error}. Emit valid compact JSON arguments matching the tool schema."
                    ),
                });
                self.append_tool_result(ctx, &id, false, &content, &[])
                    .await?;
                return Ok(failed_result(id, content));
            }
        };
        let args = match apply_chain_with_panic_catch_tool(
            &self.callbacks.before_tool,
            ctx,
            tool,
            args,
            "before_tool",
        )? {
            ChainResult::Abort(error, _) => {
                let skipped = serde_json::json!({ "skipped": true });
                self.append_tool_result(ctx, &id, true, &skipped, &[])
                    .await?;
                let content = serde_json::json!({
                    "code": error.code(),
                    "error": error.to_string(),
                });
                return Ok(failed_result(id, content));
            }
            ChainResult::Replaced(replacement) => replacement,
        };
        let (ok, content, media) = self.invoke_tool(ctx, &id, tool, args).await?;
        self.append_tool_result(ctx, &id, ok, &content, &media)
            .await?;
        Ok(ConversationTurn::ToolResult {
            call_id: id,
            ok,
            content,
            media,
        })
    }

    /// Invoke `tool` with `args` for provider call `id`, then the `after_tool`
    /// callbacks. Returns whether the call succeeded, its content, and its
    /// media, which a failed or replaced-by-error result never has.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::CallbackPanic`] when an `after_tool` callback
    /// panics.
    async fn invoke_tool(
        &self,
        ctx: &AgentContext,
        id: &str,
        tool: &dyn AgentTool,
        args: Value,
    ) -> AgentResult<(bool, Value, Vec<MediaRef>)> {
        let (result, media) = match tool.invoke_content(id, args).await {
            Ok(output) => (Ok(output.value), output.media),
            Err(error) => (Err(error), Vec::new()),
        };
        Ok(
            match apply_chain_with_panic_catch_tool_result(
                &self.callbacks.after_tool,
                ctx,
                tool,
                result,
                "after_tool",
            )? {
                ChainResult::Replaced(Ok(value)) => (true, value, media),
                ChainResult::Replaced(Err(error)) => {
                    record_error(&Span::current(), &error.code());
                    let mut content = serde_json::json!({
                        "code": error.code(),
                        "error": error.to_string(),
                    });
                    if let Some(details) = error.safe_details() {
                        content["details"] = details.clone();
                    }
                    (false, content, Vec::new())
                }
                ChainResult::Abort(error, _) => {
                    record_error(&Span::current(), error.code());
                    let content = serde_json::json!({
                        "code": error.code(),
                        "error": error.to_string(),
                    });
                    (false, content, Vec::new())
                }
            },
        )
    }

    /// Journal the result of provider call `id`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::JournalAppendFailed`] when the append fails.
    async fn append_tool_result(
        &self,
        ctx: &AgentContext,
        id: &str,
        ok: bool,
        output: &Value,
        media: &[MediaRef],
    ) -> AgentResult<()> {
        self.append_tool_event(JournalEvent::ToolResult {
            iteration: ctx.iteration,
            call_id: id.to_owned(),
            ok,
            output: output.clone(),
            media: media.to_vec(),
        })
        .await
    }

    /// Append one tool `event` to the journal.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::JournalAppendFailed`] when the append fails.
    async fn append_tool_event(&self, event: JournalEvent) -> AgentResult<()> {
        self.journal
            .append(event)
            .await
            .map_err(|source| AgentError::JournalAppendFailed { source })
    }
}

/// The failed result of provider call `call_id`, telling the model why.
const fn failed_result(call_id: String, content: Value) -> ConversationTurn {
    ConversationTurn::ToolResult {
        call_id,
        ok: false,
        content,
        media: Vec::new(),
    }
}

/// Describe the attached `tools` as the provider request declares them.
pub(super) fn tool_descriptors(tools: &[Arc<dyn AgentTool>]) -> Vec<ToolDescriptor> {
    tools
        .iter()
        .map(|tool| ToolDescriptor {
            name: tool.name().to_owned(),
            description: tool.description().to_owned(),
            parameters: tool.input_schema(),
        })
        .collect()
}

/// Decodes top-level fields of `args` that Gemini projected from an open
/// untyped object into a JSON-encoded object string (via
/// `skald_spec::request::gemini_projected_open_object_fields`).
///
/// Leaves all other fields untouched.
///
/// # Errors
///
/// Returns why a projected string does not decode to a JSON object.
fn decode_gemini_projected_open_objects(
    schema: &serde_json::Value,
    mut args: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let fields = skald_spec::request::gemini_projected_open_object_fields(schema);
    if fields.is_empty() {
        return Ok(args);
    }
    let Some(obj) = args.as_object_mut() else {
        return Ok(args);
    };
    for field in fields {
        if let Some(serde_json::Value::String(raw_json)) = obj.get(&field) {
            let parsed: serde_json::Value = serde_json::from_str(raw_json).map_err(|error| {
                format!("field `{field}` must be a valid JSON object string: {error}")
            })?;
            if !parsed.is_object() {
                return Err(format!(
                    "field `{field}` JSON string must decode to a JSON object"
                ));
            }
            obj.insert(field, parsed);
        }
    }
    Ok(args)
}

/// What replaces a sensitive value in the journal.
const REDACTED: &str = "<REDACTED>";
/// Argument names whose values never reach the journal, compared in lowercase.
const SENSITIVE_FIELDS: &[&str] = &["password", "api_key", "secret", "token", "authorization"];

/// Return `value` with every sensitive field, at any depth, redacted.
fn redact_tool_args(mut value: serde_json::Value) -> serde_json::Value {
    redact_in_place(&mut value);
    value
}

/// Redact every sensitive field of `value`, at any depth.
fn redact_in_place(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if SENSITIVE_FIELDS.contains(&key.to_lowercase().as_str()) {
                    *val = serde_json::Value::String(REDACTED.to_owned());
                } else {
                    redact_in_place(val);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_in_place(item);
            }
        }
        _ => {}
    }
}
