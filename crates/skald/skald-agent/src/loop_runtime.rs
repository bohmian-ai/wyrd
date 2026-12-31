//! Bounded tool loop for `skald-agent`.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

mod tool_dispatch;

use std::future::Future;
use std::ops::ControlFlow;
use std::sync::Arc;

use skald_prompt::Prompt;
use skald_providers::ProviderError;
use skald_runtime::{
    ProviderRegistry, SkaldRuntimeError, dispatch, dispatch_compact, dispatch_count_input_tokens,
    genai_provider_name, record_error,
};
use skald_spec::{
    ContextUsage, MessageNum, ProviderName, ProviderRequest, ProviderResponse, ResponseType,
    TokenUsage,
};
use tracing::{Instrument, Span, field, info_span};

use crate::agent::Agent;
use crate::callbacks::{
    AgentContext, ChainResult, apply_before_agent_chain_with_panic_catch,
    apply_chain_with_panic_catch,
};
use crate::compaction::{
    apply_summary_candidate, build_native_candidate, build_summary_conversation, split_for_summary,
};
use crate::context::{CompactionMethod, ContextAccounting, ContextDecision};
use crate::conversation::{Conversation, ConversationTurn};
use crate::error::{AgentError, AgentResult};
use crate::gateway::provider_error_retryable;
use crate::journal::JournalEvent;
use crate::request_builder::{
    assistant_message, extract_messages, prepare_summary_request, request_from_conversation,
    validate_prompt_loop_request,
};
use crate::run::{AgentRun, FinishReason};
use crate::session::{
    Role, SessionCompaction, SessionExchange, SessionId, SessionTurn,
    session_turn_to_conversation_turn,
};
use crate::structured::{StructuredOutput, bounded_correction};
use tool_dispatch::{ToolCall, tool_descriptors};

/// Maximum transient retries for a single compaction provider call (native or
/// summary). At most one successful compaction is allowed per pending normal
/// model call.
const MAX_COMPACTION_TRANSIENT_RETRIES: u8 = 2;

/// A final answer: its text, its provider response, and its parsed
/// structured output when the Prompt declares a schema.
type Answer = (
    String,
    ProviderResponse,
    Option<serde_json::Map<String, serde_json::Value>>,
);

impl Agent {
    /// Run the bounded tool loop for `input` against a live provider
    /// registry, optionally continuing session `session_id`.
    ///
    /// The run journals `AgentStart`, seeds recent session turns, appends the
    /// user turn to the session, applies `before_agent` callbacks, renders the
    /// Agent's own Prompt, and drives the bounded loop inside one
    /// `invoke_agent` span. A `wyrd_gateway` execution route sends every model
    /// call through the Agent's gateway caller; otherwise the Agent's provider
    /// override, when set, replaces `providers`.
    ///
    /// When [`RunConfig::timeout`](crate::RunConfig) is set, everything up to
    /// the loop result is bounded by it; on expiry the in-flight provider or
    /// tool work is dropped and the run fails with [`AgentError::Timeout`].
    /// The terminal `AgentFinish` or `AgentError` journal append happens after
    /// that bound and is best effort: its failure is logged and never changes
    /// the result. A caller that must bound settlement too races this future
    /// against its own fixed deadline and drops it. Dropping the future cancels all outstanding work; events and
    /// session turns already appended stay recorded.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::InvalidArgument`] before any IO when a
    /// `wyrd_gateway` route has no gateway caller or a non-gateway model,
    /// [`AgentError::JournalAppendFailed`] when a non-terminal journal
    /// append fails, session read or append failures, callback panics, Prompt
    /// rendering and loop-shape errors, provider and tool failures, an
    /// answer still violating the response schema at the last iteration, an
    /// exhausted iteration budget, or
    /// [`AgentError::Timeout`].
    pub async fn run_with(
        &self,
        providers: &ProviderRegistry,
        session_id: Option<SessionId>,
        input: &str,
    ) -> AgentResult<AgentRun> {
        let gateway = self.route_registry(&self.prompt)?;
        let providers = gateway
            .as_ref()
            .unwrap_or_else(|| self.effective_providers(providers));
        let span = self.invoke_agent_span(&self.prompt);
        async move {
            const MAX_JOURNAL_INPUT_CHARS: usize = 4096;

            let body = async {
                let journal_input = if input.len() > MAX_JOURNAL_INPUT_CHARS {
                    format!("{}… [truncated]", &input[..MAX_JOURNAL_INPUT_CHARS])
                } else {
                    input.to_owned()
                };
                self.journal
                    .append(JournalEvent::AgentStart {
                        agent_id: self.id.clone(),
                        input: journal_input,
                        session_id: session_id.as_ref().map(|id| id.as_str().to_owned()),
                    })
                    .await
                    .map_err(|source| AgentError::JournalAppendFailed { source })?;

                // Refuse a request shape the loop cannot drive before any
                // session turn is converted into its dialect.
                validate_prompt_loop_request(&self.id, &self.prompt.native().request)?;
                let mut conversation = Conversation::new();
                if let Some(session_id) = session_id.as_ref() {
                    self.seed_session_recent(
                        session_id,
                        &self.prompt.native().request,
                        &mut conversation,
                    )
                    .await?;
                }
                conversation.append_user(input);
                self.append_session_turn(
                    session_id.as_ref(),
                    SessionTurn {
                        role: Role::User,
                        content: input.to_owned(),
                        call_id: None,
                        media: Vec::new(),
                        failed: false,
                        exchange: None,
                        compaction: None,
                    },
                )
                .await?;
                let ctx =
                    self.agent_context_with_session(session_id.as_ref(), 0, &conversation, None);
                match apply_before_agent_chain_with_panic_catch(
                    &self.callbacks.before_agent,
                    &ctx,
                    input.to_owned(),
                    "before_agent",
                )? {
                    ChainResult::Abort(error, _) => {
                        return Ok(AgentRun {
                            output: String::new(),
                            final_response: None,
                            iterations: 0,
                            finish_reason: FinishReason::CallbackAborted,
                            conversation,
                            error: Some(error),
                            errors: Vec::new(),
                            structured_output: None,
                            context_usage: None,
                            compaction_usage: None,
                        });
                    }
                    ChainResult::Replaced(input) => {
                        replace_seed_user_turn(&mut conversation, input);
                    }
                }
                let rendered =
                    self.prompt
                        .render_native(&[])
                        .map_err(|err| AgentError::Prompt {
                            agent: self.id.clone(),
                            detail: err.to_string(),
                        })?;
                let seed_messages = extract_messages(&self.id, &rendered)?;
                self.run_loop(
                    providers,
                    RunLoopInputs {
                        template: rendered,
                        seed_messages,
                        conversation,
                        session_id: session_id.as_ref(),
                        model: &self.prompt.native().model,
                    },
                )
                .await
            };

            self.settle(body).await
        }
        .instrument(span)
        .await
    }

    /// Bound the run `body` by the configured timeout, then journal and record
    /// its result, whichever way it ended.
    ///
    /// The terminal journal append is best effort: its failure is logged and
    /// never changes the result.
    ///
    /// # Errors
    ///
    /// Returns the failure of `body`, or [`AgentError::Timeout`] when the
    /// timeout drops it.
    async fn settle(
        &self,
        body: impl Future<Output = AgentResult<AgentRun>>,
    ) -> AgentResult<AgentRun> {
        let result = match self.run_config.timeout {
            Some(duration) => match tokio::time::timeout(duration, body).await {
                Ok(result) => result,
                Err(_elapsed) => Err(AgentError::Timeout { duration }),
            },
            None => body.await,
        };

        if let Err(e) = self.append_terminal_journal_event(&result).await {
            tracing::warn!("failed to append terminal journal event: {e}");
        }
        record_agent_outcome(&result);
        result
    }

    /// Run the bounded tool loop driven by explicit `prompt` rendered with
    /// variable substitutions `vars`, with no session.
    ///
    /// Delegates to [`Self::run_prompt_with_session`] with `session_id = None`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::run_prompt_with_session`].
    pub async fn run_prompt(
        &self,
        providers: &ProviderRegistry,
        prompt: &Prompt,
        vars: &[(&str, &str)],
    ) -> AgentResult<AgentRun> {
        self.run_prompt_with_session(providers, prompt, vars, None)
            .await
    }

    /// Run the bounded tool loop driven by explicit `prompt` rendered with
    /// variable substitutions `vars`, optionally continuing session `session_id`.
    ///
    /// The run journals `AgentStart` (including `session_id` when set), renders
    /// `prompt`, refuses a provider that differs from the Agent's own Prompt,
    /// seeds recent turns or the latest persisted [`SessionCompaction`]
    /// checkpoint from the Agent's session store when `session_id` is `Some`,
    /// and drives the bounded loop inside one `invoke_agent` span whose model
    /// is the explicit Prompt's model. New turns and compaction checkpoints are
    /// persisted to the session store so a later invocation can recover from
    /// the compacted continuation without replaying completed tool calls.
    ///
    /// A `wyrd_gateway` execution route sends every model call to
    /// `<deployment>/<prompt model>` through the Agent's gateway caller;
    /// otherwise the Agent's provider override, when set, replaces `providers`.
    /// A fixed decision Prompt (Jev `systemone` or Gemini Decisions) has no
    /// loop: it is dispatched once by [`Self::call_once`].
    ///
    /// Timeout, cancellation, and terminal-journal behavior match
    /// [`Self::run_with`]: the optional run timeout bounds the loop, the
    /// terminal journal append afterward is best effort, and dropping the
    /// future cancels outstanding work.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::InvalidArgument`] before any IO when a
    /// `wyrd_gateway` route has no gateway caller or a non-gateway model,
    /// [`AgentError::JournalAppendFailed`] when a non-terminal journal
    /// append fails, [`AgentError::SessionRecentFailed`] or
    /// [`AgentError::SessionAppendFailed`] on session backend failures,
    /// [`AgentError::Prompt`] when rendering fails or a fixed decision Agent
    /// has tools, [`AgentError::ProviderMismatch`] when `prompt` targets
    /// another provider, loop-shape, provider, tool, and structured-output
    /// failures, an exhausted iteration budget, or [`AgentError::Timeout`].
    pub async fn run_prompt_with_session(
        &self,
        providers: &ProviderRegistry,
        prompt: &Prompt,
        vars: &[(&str, &str)],
        session_id: Option<SessionId>,
    ) -> AgentResult<AgentRun> {
        let gateway = self.route_registry(prompt)?;
        let providers = gateway
            .as_ref()
            .unwrap_or_else(|| self.effective_providers(providers));
        let span = self.invoke_agent_span(prompt);
        async move {
            let body = async {
                self.journal
                    .append(JournalEvent::AgentStart {
                        agent_id: self.id.clone(),
                        input: String::new(),
                        session_id: session_id.as_ref().map(|id| id.as_str().to_owned()),
                    })
                    .await
                    .map_err(|source| AgentError::JournalAppendFailed { source })?;

                let rendered = prompt
                    .render_native(vars)
                    .map_err(|err| AgentError::Prompt {
                        agent: self.id.clone(),
                        detail: err.to_string(),
                    })?;
                let request_provider = prompt.native().provider();
                let agent_provider = self.prompt.native().provider();
                if request_provider != agent_provider {
                    return Err(AgentError::ProviderMismatch {
                        agent: self.id.clone(),
                        agent_provider,
                        prompt_provider: request_provider,
                    });
                }
                if rendered.answers_structured() {
                    return self
                        .call_once(providers, rendered, &prompt.native().model)
                        .await;
                }
                let seed_messages = extract_messages(&self.id, &rendered)?;
                let mut conversation = Conversation::new();
                if let Some(session_id) = session_id.as_ref() {
                    self.seed_session_recent(session_id, &rendered, &mut conversation)
                        .await?;
                }
                self.run_loop(
                    providers,
                    RunLoopInputs {
                        template: rendered,
                        seed_messages,
                        conversation,
                        session_id: session_id.as_ref(),
                        model: &prompt.native().model,
                    },
                )
                .await
            };

            self.settle(body).await
        }
        .instrument(span)
        .await
    }

    /// Dispatches a rendered fixed decision `request` (Jev `systemone` or
    /// Gemini Decisions) once, with no tool loop, journaling the call and its
    /// result as iteration 0.
    ///
    /// Fixed decision protocols are non-conversational single-shot dispatches
    /// outside the conversational context-accounting loop; `run_config` is
    /// still validated before dispatch and `context_usage` remains `None`.
    /// The run's output is the JSON of the keyed answers, and the typed
    /// answer is its final response. `model` labels the inference span when the
    /// request names none.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::InvalidArgument`] when `run_config` is invalid,
    /// [`AgentError::Prompt`] when the Agent has tools, which a
    /// decision protocol cannot call, [`AgentError::JournalAppendFailed`] when a journal append
    /// fails, and [`AgentError::Provider`] when dispatch fails.
    ///
    /// # Panics
    ///
    /// Never in practice: string-keyed decision answers always serialize.
    async fn call_once(
        &self,
        providers: &ProviderRegistry,
        request: ProviderRequest,
        model: &str,
    ) -> AgentResult<AgentRun> {
        self.run_config.validate()?;
        if !self.tools.is_empty() {
            return Err(AgentError::Prompt {
                agent: self.id.clone(),
                detail:
                    "a fixed decision Agent (Jev systemone or Gemini Decisions) cannot call tools"
                        .to_owned(),
            });
        }
        self.append_model_journal_call(0, &request).await?;
        let provider = self.prompt.native().provider();
        let response = dispatch(providers, provider, &request, Some(model)).await;
        let finish_reason = match &response {
            Ok(response) => response_finish_reason(response),
            Err(error) => format!("provider_error:{error}"),
        };
        self.append_model_journal_result(0, finish_reason, response.is_err())
            .await?;
        let response = response.map_err(AgentError::Provider)?;
        let output = match &response {
            ProviderResponse::JevSystemOne(answer) => {
                serde_json::to_string(&answer.answers).expect("Jev answers are string-keyed JSON")
            }
            ProviderResponse::GeminiDecisions(answer) => serde_json::to_string(&answer.answers)
                .expect("Decisions answers are string-keyed JSON"),
            _ => String::new(),
        };
        Ok(AgentRun {
            output,
            final_response: Some(Arc::new(response)),
            iterations: 1,
            finish_reason: FinishReason::ModelStopped,
            conversation: Conversation::new(),
            error: None,
            errors: Vec::new(),
            structured_output: None,
            context_usage: None,
            compaction_usage: None,
        })
    }

    /// Returns the structured-output check for the response schema `request`
    /// sends, reusing `current` when it already checks that schema.
    ///
    /// # Errors
    ///
    /// Returns the [`StructuredOutput::new`] failure for a schema that does
    /// not compile.
    fn structured_output(
        &self,
        request: &ProviderRequest,
        current: Option<StructuredOutput>,
    ) -> AgentResult<Option<StructuredOutput>> {
        let Some((_, schema)) = ResponseType::schema(request) else {
            return Ok(None);
        };
        match current {
            Some(current) if current.sends(schema) => Ok(Some(current)),
            _ => StructuredOutput::new(&self.id, &self.schemas, schema).map(Some),
        }
    }

    /// Runs the bounded model/tool loop inside the caller's `invoke_agent` span.
    ///
    /// Each iteration dispatches inside its GenAI inference span, journals the
    /// call and result, and runs requested tools concurrently under
    /// `execute_tool` spans until the model stops calling tools or the
    /// iteration budget is spent.
    /// A structured-output run validates every final answer against the
    /// exact response schema its outgoing request sent, after rendering and
    /// `before_model` hooks; an invalid answer stays in the conversation,
    /// followed by a bounded correction turn, and the next iteration asks
    /// again, so repairs spend the same budget as tool turns. A provider
    /// refusal without an answer is never repaired. A schema-valid answer
    /// goes to the `review_output` callback, when one is set and iterations
    /// remain, whose correction is sent the same way; if the budget ends
    /// before a later answer is accepted, the latest schema-valid answer is
    /// the run's answer.
    ///
    /// # Errors
    ///
    /// Returns `AgentError` for a zero or exhausted iteration budget, a provider,
    /// tool, journal, or session failure, and
    /// [`AgentError::StructuredOutputInvalid`] when the last iteration's answer
    /// still violates the response schema or the provider refuses to answer.
    async fn run_loop(
        &self,
        providers: &ProviderRegistry,
        inputs: RunLoopInputs<'_>,
    ) -> AgentResult<AgentRun> {
        let RunLoopInputs {
            mut template,
            seed_messages,
            conversation,
            session_id,
            model,
        } = inputs;
        let max_iterations = self.run_config.max_iterations;
        if max_iterations == 0 {
            return Err(AgentError::max_iterations(&self.id, max_iterations));
        }
        let accounting = ContextAccounting::new(&self.run_config)?;
        if !self.tools.is_empty() {
            template = template.with_tools(tool_descriptors(&self.tools));
        }
        let hooked = !self.callbacks.before_model.is_empty();
        let structured = if hooked {
            None
        } else {
            self.structured_output(&template, None)?
        };
        let mut state = LoopState {
            providers,
            provider: self.prompt.native().provider(),
            session_id,
            model,
            seed_messages,
            template,
            conversation,
            hooked,
            structured,
            accounting,
            held: None,
        };

        for iteration in 0..max_iterations {
            // Boxed, so callers hold a small future: one allocation per model call.
            if let Some(run) = Box::pin(self.iterate(&mut state, iteration)).await? {
                return Ok(run);
            }
        }

        // A reviewed answer whose correction spent the rest of the budget on
        // tool calls is still the run's answer.
        match state.held.take() {
            Some(answer) => {
                let ctx = self.loop_context(&state, max_iterations - 1);
                self.finish(
                    &ctx,
                    answer,
                    max_iterations,
                    state.conversation,
                    state.accounting.compaction_usage(),
                )
            }
            None => Err(AgentError::max_iterations(&self.id, max_iterations)),
        }
    }

    /// Run one loop iteration: prepare and dispatch the model call, then either
    /// answer or run the tools it called. Returns the finished run, or `None`
    /// when the loop continues.
    ///
    /// # Errors
    ///
    /// Returns the first request, context-budget, provider, callback, tool,
    /// journal, or session failure, and
    /// [`AgentError::StructuredOutputInvalid`] as [`Self::conclude`] does.
    async fn iterate(
        &self,
        state: &mut LoopState<'_>,
        iteration: u32,
    ) -> AgentResult<Option<AgentRun>> {
        self.journal
            .append(JournalEvent::Iteration { index: iteration })
            .await
            .map_err(|source| AgentError::JournalAppendFailed { source })?;

        let prepared = match self.hook_request(state, iteration)? {
            ControlFlow::Continue(replaced) => self.fit_context(state, iteration, replaced).await?,
            ControlFlow::Break(error) => ControlFlow::Break(error),
        };
        let replaced = match prepared {
            ControlFlow::Continue(replaced) => replaced,
            ControlFlow::Break(error) => {
                self.append_model_journal_call_result(ModelJournalCallRecord {
                    iteration,
                    request: &state.template,
                    finish_reason: "callback_aborted".to_owned(),
                    synthetic: true,
                })
                .await?;
                return Ok(Some(state.aborted(iteration, error)));
            }
        };

        let ctx = self.loop_context(state, iteration);
        let request = replaced.as_ref().unwrap_or(&state.template);
        let response = self.call_model(state, iteration, request).await?;
        let response = match apply_chain_with_panic_catch(
            &self.callbacks.after_model,
            &ctx,
            response,
            "after_model",
        )? {
            ChainResult::Abort(error, _) => return Ok(Some(state.aborted(iteration, error))),
            ChainResult::Replaced(replacement) => replacement,
        };

        let message = assistant_message(&self.id, &response)?;
        let calls = ToolCall::from_response(&response);
        if calls.is_empty() {
            return self
                .conclude(state, iteration, &ctx, message, response)
                .await;
        }
        self.run_tools(state, &ctx, message, &response, calls)
            .await?;
        Ok(None)
    }

    /// Build the callback context for `iteration` of the run in `state`.
    fn loop_context(&self, state: &LoopState<'_>, iteration: u32) -> AgentContext {
        self.agent_context_with_session(
            state.session_id,
            iteration,
            &state.conversation,
            state.accounting.current_usage(),
        )
    }

    /// Rebuild the template's messages from the conversation and pass it through
    /// the `before_model` hooks. Continues with the request a hook sends in
    /// place of the template, whose schema then checks the answer, or breaks
    /// with the error a hook aborted with.
    ///
    /// # Errors
    ///
    /// Returns a request rebuild failure, a hook panic, or the
    /// [`StructuredOutput::new`] failure for a schema that does not compile.
    fn hook_request(
        &self,
        state: &mut LoopState<'_>,
        iteration: u32,
    ) -> AgentResult<ControlFlow<wyrd_spec::error::WyrdError, Option<ProviderRequest>>> {
        request_from_conversation(
            &self.id,
            &mut state.template,
            &state.seed_messages,
            &state.conversation,
        )?;
        // A hook may replace the request, so only a hooked run copies it.
        if !state.hooked {
            return Ok(ControlFlow::Continue(None));
        }
        let ctx = self.loop_context(state, iteration);
        let sent = self.apply_before_model(&ctx, &state.template)?;
        if let ControlFlow::Continue(replacement) = &sent {
            // The outgoing request, after hooks, owns the schema its answer
            // must satisfy.
            state.structured = self.structured_output(replacement, state.structured.take())?;
        }
        Ok(sent.map_continue(Some))
    }

    /// Pass a copy of `request` through the `before_model` hooks. Continues with
    /// the request to send, or breaks with the error a hook aborted with.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::CallbackPanic`] when a hook panics.
    fn apply_before_model(
        &self,
        ctx: &AgentContext,
        request: &ProviderRequest,
    ) -> AgentResult<ControlFlow<wyrd_spec::error::WyrdError, ProviderRequest>> {
        let chain = apply_chain_with_panic_catch(
            &self.callbacks.before_model,
            ctx,
            request.clone(),
            "before_model",
        )?;
        Ok(match chain {
            ChainResult::Abort(error, _) => ControlFlow::Break(error),
            ChainResult::Replaced(replacement) => ControlFlow::Continue(replacement),
        })
    }

    /// Account the pending request, `replaced` or the template, against the
    /// context budget, compacting the conversation when the policy asks for it.
    /// Continues with the replacement to dispatch, if any, or breaks with the
    /// error a `before_model` hook aborted the compacted request with.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::ContextOverflow`] when the request exceeds the
    /// budget and may not be compacted, and accounting, compaction, and journal
    /// failures.
    async fn fit_context(
        &self,
        state: &mut LoopState<'_>,
        iteration: u32,
        replaced: Option<ProviderRequest>,
    ) -> AgentResult<ControlFlow<wyrd_spec::error::WyrdError, Option<ProviderRequest>>> {
        let prepared = replaced.as_ref().unwrap_or(&state.template);
        let usage = self
            .account_request(state.providers, &state.provider, prepared)
            .await?;
        let decision = state.accounting.evaluate_preflight(&self.id, usage)?;
        let max_context_tokens = state.accounting.policy().max_context_tokens();
        let effective_trigger_tokens = state.accounting.policy().effective_trigger_tokens();
        tracing::debug!(
            agent_id = %self.id,
            iteration,
            input_tokens = usage.input_tokens,
            reserved_output_tokens = usage.reserved_output_tokens,
            total_tokens = usage.total_tokens(),
            max_context_tokens,
            effective_trigger_tokens,
            accounting_method = ?usage.accounting_method,
            "preflight context accounted"
        );
        self.journal
            .append(JournalEvent::ContextAccounted {
                iteration,
                usage,
                max_context_tokens,
                effective_trigger_tokens,
            })
            .await
            .map_err(|source| AgentError::JournalAppendFailed { source })?;

        let before_usage = match decision {
            ContextDecision::Admit { .. } => return Ok(ControlFlow::Continue(replaced)),
            ContextDecision::Stop {
                usage,
                max_context_tokens,
            } => {
                return Err(AgentError::ContextOverflow {
                    agent: self.id.clone(),
                    input_tokens: usage.input_tokens,
                    reserved_output_tokens: usage.reserved_output_tokens,
                    total_tokens: usage.total_tokens(),
                    max_context_tokens,
                });
            }
            ContextDecision::Compact { usage, .. } => usage,
        };
        let compacted = self
            .compact_for_pending_call(CompactionInputs {
                providers: state.providers,
                provider: &state.provider,
                model: state.model,
                iteration,
                before_usage,
                prepared_request: prepared,
                template: &state.template,
                seed_messages: &state.seed_messages,
                conversation: &state.conversation,
                session_id: state.session_id,
                hooked: state.hooked,
                accounting: &mut state.accounting,
            })
            .await?;
        let committed = match compacted {
            CompactionOutcome::Aborted(error) => return Ok(ControlFlow::Break(error)),
            CompactionOutcome::Committed(committed) => *committed,
        };
        state.conversation = committed.conversation;
        state.template = committed.template;
        if let Some(replacement) = &committed.replaced {
            state.structured = self.structured_output(replacement, state.structured.take())?;
        }
        Ok(ControlFlow::Continue(committed.replaced))
    }

    /// Dispatch `request` to the run's provider, journaling the call and its
    /// result, failed or not, as `iteration`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::JournalAppendFailed`] when a journal append fails,
    /// and [`AgentError::Provider`] when dispatch fails.
    async fn call_model(
        &self,
        state: &LoopState<'_>,
        iteration: u32,
        request: &ProviderRequest,
    ) -> AgentResult<ProviderResponse> {
        self.append_model_journal_call(iteration, request).await?;
        let provider = state.provider.clone();
        let response = dispatch(state.providers, provider, request, Some(state.model)).await;
        let finish_reason = match &response {
            Ok(response) => response_finish_reason(response),
            Err(error) => format!("provider_error:{error}"),
        };
        self.append_model_journal_result(iteration, finish_reason, response.is_err())
            .await?;
        response.map_err(AgentError::Provider)
    }

    /// Take `response`, which called no tools, as the run's answer. Returns the
    /// finished run, or `None` after sending back a correction.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::StructuredOutputInvalid`] when the provider refused
    /// without an answer, or the last iteration's answer violates the schema and
    /// no reviewed answer is held, and session or callback failures.
    async fn conclude(
        &self,
        state: &mut LoopState<'_>,
        iteration: u32,
        ctx: &AgentContext,
        message: MessageNum,
        response: ProviderResponse,
    ) -> AgentResult<Option<AgentRun>> {
        let invalid = |violations| AgentError::StructuredOutputInvalid {
            agent: self.id.clone(),
            violations,
        };
        state.conversation.append_assistant(message);
        self.append_session_turn(state.session_id, assistant_turn(&response))
            .await?;
        let output = response_text(&response);
        if state.structured.is_some() && output.trim().is_empty() && response.adapter().refused() {
            return Err(invalid(vec![
                "provider refused without an answer".to_owned(),
            ]));
        }
        let last = iteration + 1 == self.run_config.max_iterations;
        // The answer that ends the run, or the correction to send.
        let step = match state.structured.as_ref().map(|s| s.check(&output)) {
            None => Ok((output, response, None)),
            Some(Ok(map)) => {
                let correction = match &self.callbacks.review_output {
                    Some(review) if !last => review(ctx, &map).await,
                    _ => None,
                };
                let answer = (output, response, Some(map));
                match correction {
                    None => Ok(answer),
                    Some(correction) => {
                        state.held = Some(answer);
                        Err(bounded_correction(correction))
                    }
                }
            }
            Some(Err(rejection)) if last => match state.held.take() {
                Some(answer) => Ok(answer),
                None => return Err(invalid(rejection.violations)),
            },
            Some(Err(rejection)) => Err(rejection.correction),
        };
        match step {
            Ok(answer) => self
                .finish(
                    ctx,
                    answer,
                    iteration + 1,
                    std::mem::take(&mut state.conversation),
                    state.accounting.compaction_usage(),
                )
                .map(Some),
            Err(correction) => {
                state.conversation.append_user(correction.as_str());
                self.append_session_turn(
                    state.session_id,
                    SessionTurn {
                        role: Role::User,
                        content: correction,
                        call_id: None,
                        media: Vec::new(),
                        failed: false,
                        exchange: None,
                        compaction: None,
                    },
                )
                .await?;
                Ok(None)
            }
        }
    }

    /// Run the tool `calls` of `response` and append them with every result to
    /// the conversation and the session.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::ToolNotInAgent`], before any tool runs, for the
    /// first call that names no attached tool, and callback panics and journal
    /// or session failures.
    async fn run_tools(
        &self,
        state: &mut LoopState<'_>,
        ctx: &AgentContext,
        message: MessageNum,
        response: &ProviderResponse,
        calls: Vec<ToolCall>,
    ) -> AgentResult<()> {
        state.conversation.append_assistant(message.clone());
        let results = self.execute_tools(ctx, response, calls).await?;
        // The calls join the session in one turn with every result, so
        // a continued session never holds a call without its result or
        // a result without its call, whichever append fails.
        let mut exchange = SessionExchange {
            message,
            results: Vec::with_capacity(results.len()),
        };
        for turn in results {
            if let ConversationTurn::ToolResult {
                call_id,
                ok,
                content,
                media,
            } = &turn
            {
                exchange.results.push(SessionTurn {
                    role: Role::Tool,
                    content: content.to_string(),
                    call_id: Some(call_id.clone()),
                    media: media.clone(),
                    failed: !ok,
                    exchange: None,
                    compaction: None,
                });
            }
            state.conversation.push(turn);
        }
        let mut turn = assistant_turn(response);
        turn.exchange = Some(exchange);
        self.append_session_turn(state.session_id, turn).await
    }

    /// Account for the prepared outgoing `request` using the provider adapter's
    /// token calculation and the request's reserved output budget.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::ContextAccountingUnsupported`] when the request
    /// dialect, media/content shape, or provider cannot establish a hard token
    /// bound, and [`AgentError::Provider`] for transport or registry failures.
    async fn account_request(
        &self,
        providers: &ProviderRegistry,
        provider: &ProviderName,
        request: &ProviderRequest,
    ) -> AgentResult<ContextUsage> {
        let reserved_output_tokens = request.reserved_output_tokens().map_err(|err| {
            AgentError::ContextAccountingUnsupported {
                agent: self.id.clone(),
                detail: err.to_string(),
            }
        })?;
        let input = dispatch_count_input_tokens(providers, provider.clone(), request)
            .await
            .map_err(|err| match &err {
                SkaldRuntimeError::Provider {
                    source: ProviderError::BadRequest { .. } | ProviderError::VariantMismatch { .. },
                    ..
                } => AgentError::ContextAccountingUnsupported {
                    agent: self.id.clone(),
                    detail: err.to_string(),
                },
                _ => AgentError::Provider(err),
            })?;
        Ok(ContextUsage::new(input, reserved_output_tokens))
    }

    /// Run at most one compaction for the pending normal model call: native
    /// compaction first, falling back to a bounded same-model summary call with
    /// tools disabled when the route does not support native compaction.
    ///
    /// Rebuilds the outgoing request, recounts it, and validates fit against
    /// `max_context_tokens` before committing any replacement or checkpoint.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::ContextCompactionFailed`] when compaction fails,
    /// produces invalid/empty output, cannot split immutable input, or still
    /// exceeds `max_context_tokens` after recounting.
    async fn compact_for_pending_call(
        &self,
        inputs: CompactionInputs<'_>,
    ) -> AgentResult<CompactionOutcome> {
        let CompactionInputs {
            providers,
            provider,
            model,
            iteration,
            before_usage,
            prepared_request,
            template,
            seed_messages,
            conversation,
            session_id,
            hooked,
            accounting,
        } = inputs;

        let native = self
            .native_candidate(
                providers,
                provider,
                model,
                prepared_request,
                conversation,
                accounting,
            )
            .await?;
        let (method, (candidate_conversation, call_usage)) = match native {
            Some(candidate) => (CompactionMethod::Native, candidate),
            None => (
                CompactionMethod::Summary,
                self.summary_candidate(
                    providers,
                    provider,
                    model,
                    template,
                    conversation,
                    accounting,
                )
                .await?,
            ),
        };
        let mut candidate_template = template.clone();
        request_from_conversation(
            &self.id,
            &mut candidate_template,
            seed_messages,
            &candidate_conversation,
        )
        .map_err(|err| AgentError::ContextCompactionFailed {
            agent: self.id.clone(),
            detail: format!("compacted continuation failed request rebuild: {err}"),
        })?;

        let mut candidate_replaced = None;
        if hooked {
            let ctx = self.agent_context_with_session(
                session_id,
                iteration,
                &candidate_conversation,
                accounting.current_usage(),
            );
            match self.apply_before_model(&ctx, &candidate_template)? {
                ControlFlow::Break(error) => return Ok(CompactionOutcome::Aborted(error)),
                ControlFlow::Continue(replacement) => candidate_replaced = Some(replacement),
            }
        }

        let recounted_request = candidate_replaced.as_ref().unwrap_or(&candidate_template);
        let after_usage = self
            .account_request(providers, provider, recounted_request)
            .await?;
        accounting.validate_compacted(&self.id, after_usage)?;

        self.append_session_turn(session_id, checkpoint_turn(method, &candidate_conversation))
            .await?;

        tracing::info!(
            agent_id = %self.id,
            iteration,
            method = method.as_str(),
            before_input_tokens = before_usage.input_tokens,
            before_total_tokens = before_usage.total_tokens(),
            after_input_tokens = after_usage.input_tokens,
            after_total_tokens = after_usage.total_tokens(),
            "active context compacted"
        );
        self.journal
            .append(JournalEvent::ContextCompacted {
                iteration,
                method,
                before: before_usage,
                after: after_usage,
                compaction_usage: call_usage,
            })
            .await
            .map_err(|source| AgentError::JournalAppendFailed { source })?;

        Ok(CompactionOutcome::Committed(Box::new(
            CommittedCompaction {
                conversation: candidate_conversation,
                template: candidate_template,
                replaced: candidate_replaced,
            },
        )))
    }

    /// Compact `conversation` through the provider's own compaction of
    /// `prepared`, returning it with the call's reported usage, which
    /// `accounting` also records, or `None` when the route has no native
    /// compaction.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::ContextCompactionFailed`] when the call fails or
    /// its continuation is invalid.
    async fn native_candidate(
        &self,
        providers: &ProviderRegistry,
        provider: &ProviderName,
        model: &str,
        prepared: &ProviderRequest,
        conversation: &Conversation,
        accounting: &mut ContextAccounting,
    ) -> AgentResult<Option<(Conversation, Option<TokenUsage>)>> {
        let native = self
            .retry_compaction_call("native", || {
                dispatch_compact(providers, provider.clone(), prepared, Some(model))
            })
            .await?;
        let Some(native) = native else {
            return Ok(None);
        };
        if let Some(usage) = &native.usage {
            accounting.record_compaction_usage(usage);
        }
        let candidate =
            build_native_candidate(conversation, native.continuation).map_err(|detail| {
                AgentError::ContextCompactionFailed {
                    agent: self.id.clone(),
                    detail,
                }
            })?;
        Ok(Some((candidate, native.usage)))
    }

    /// Summarize the older turns of `conversation` with one bounded call to the
    /// same `model`, tools disabled, and return the compacted conversation with
    /// the call's reported usage, which `accounting` also records.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::ContextCompactionFailed`] when no complete exchange
    /// can be compacted, the summary request cannot be built or accounted, the
    /// call fails, or its summary is empty, and the
    /// [`ContextAccounting::admit_summary_request`] refusal when the request
    /// itself does not fit.
    async fn summary_candidate(
        &self,
        providers: &ProviderRegistry,
        provider: &ProviderName,
        model: &str,
        template: &ProviderRequest,
        conversation: &Conversation,
        accounting: &mut ContextAccounting,
    ) -> AgentResult<(Conversation, Option<TokenUsage>)> {
        let failed = |detail: String| AgentError::ContextCompactionFailed {
            agent: self.id.clone(),
            detail,
        };
        let split = split_for_summary(conversation).ok_or_else(|| {
            failed(
                "no complete exchanges available to compact; input exceeds context budget"
                    .to_owned(),
            )
        })?;
        let summary_conv =
            build_summary_conversation(&split.older_turns, split.initial_task.as_ref());
        let mut summary_request = template.clone();
        let summary_max_out =
            u32::try_from((accounting.policy().max_context_tokens() / 4).clamp(128, 2048))
                .unwrap_or(2048);
        prepare_summary_request(&mut summary_request, summary_max_out);
        request_from_conversation(&self.id, &mut summary_request, &[], &summary_conv)
            .map_err(|err| failed(format!("failed to build summary request: {err}")))?;

        let summary_preflight = self
            .account_request(providers, provider, &summary_request)
            .await
            .map_err(|err| {
                failed(format!(
                    "summary compaction request accounting failed: {err}"
                ))
            })?;
        accounting.admit_summary_request(&self.id, summary_preflight)?;

        let summary_response = self
            .retry_compaction_call("summary", || {
                dispatch(providers, provider.clone(), &summary_request, Some(model))
            })
            .await?;
        let summary_usage = summary_response.adapter().usage().map(|view| view.usage);
        if let Some(usage) = &summary_usage {
            accounting.record_compaction_usage(usage);
        }
        let summary_text = summary_response
            .adapter()
            .text()
            .map(|text| text.trim().to_owned())
            .unwrap_or_default();
        if summary_text.is_empty() {
            return Err(failed(
                "summary compaction returned empty summary text".to_owned(),
            ));
        }
        Ok((apply_summary_candidate(split, summary_text), summary_usage))
    }

    /// Execute one compaction provider call (`native` or `summary`) with
    /// bounded transient retries.
    async fn retry_compaction_call<T, F, Fut>(
        &self,
        label: &'static str,
        mut call: F,
    ) -> AgentResult<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = skald_runtime::SkaldRuntimeResult<T>>,
    {
        let mut attempt = 0u8;
        loop {
            match call().await {
                Ok(result) => return Ok(result),
                Err(err)
                    if attempt < MAX_COMPACTION_TRANSIENT_RETRIES
                        && runtime_error_retryable(&err) =>
                {
                    attempt += 1;
                    tracing::warn!(
                        agent_id = %self.id,
                        method = label,
                        attempt,
                        error = %err,
                        "retrying transient compaction failure"
                    );
                }
                Err(err) => {
                    return Err(AgentError::ContextCompactionFailed {
                        agent: self.id.clone(),
                        detail: format!("{label} compaction failed: {err}"),
                    });
                }
            }
        }
    }

    /// End the run with `answer`, the final text, its response, and its
    /// parsed structured output, through the `after_agent` chain.
    ///
    /// # Errors
    /// Returns [`AgentError::CallbackPanic`] when an `after_agent` callback
    /// panics.
    fn finish(
        &self,
        ctx: &AgentContext,
        answer: Answer,
        iterations: u32,
        conversation: Conversation,
        compaction_usage: Option<TokenUsage>,
    ) -> AgentResult<AgentRun> {
        let (output, response, structured_output) = answer;
        let run = AgentRun {
            output,
            final_response: Some(std::sync::Arc::new(response)),
            iterations,
            finish_reason: FinishReason::ModelStopped,
            conversation,
            error: None,
            errors: Vec::new(),
            structured_output,
            context_usage: ctx.context_usage,
            compaction_usage,
        };
        match apply_chain_with_panic_catch(&self.callbacks.after_agent, ctx, run, "after_agent")? {
            ChainResult::Abort(error, held) => Ok(AgentRun {
                output: String::new(),
                final_response: None,
                finish_reason: FinishReason::CallbackAborted,
                error: Some(error),
                structured_output: None,
                ..held
            }),
            ChainResult::Replaced(replacement) => Ok(replacement),
        }
    }

    /// Seed `conversation` with the most recent turns of `session_id`.
    ///
    /// Reads at most `session_recent_limit` turns (default 50), restores the
    /// latest [`SessionCompaction`] checkpoint when present, and converts any
    /// subsequent turns into the dialect of `request`.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::SessionRecentFailed`] when the session store
    /// cannot be read.
    async fn seed_session_recent(
        &self,
        session_id: &SessionId,
        request: &ProviderRequest,
        conversation: &mut Conversation,
    ) -> AgentResult<()> {
        let limit = self.run_config.session_recent_limit.unwrap_or(50);
        let mut recent = self
            .session
            .recent(session_id, limit)
            .await
            .map_err(|source| AgentError::SessionRecentFailed {
                session_id: session_id.as_str().to_owned(),
                source,
            })?;
        let start = if let Some(idx) = recent.iter().rposition(|turn| turn.compaction.is_some()) {
            if let Some(compaction) = recent[idx].compaction.take() {
                for turn in compaction.turns {
                    conversation.push(turn);
                }
            }
            idx + 1
        } else {
            0
        };
        for mut turn in recent.drain(start..) {
            // ponytail: an exchange replays as stored; a session continued
            // under another provider fails the dialect check instead of
            // translating its calls.
            let Some(exchange) = turn.exchange.take() else {
                conversation.push(session_turn_to_conversation_turn(turn, request));
                continue;
            };
            conversation.append_assistant(exchange.message);
            for result in exchange.results {
                conversation.push(session_turn_to_conversation_turn(result, request));
            }
        }
        Ok(())
    }

    /// Append `turn` to session `session_id` when the run is session-bound;
    /// a run without a session appends nothing.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::SessionAppendFailed`] when the session store
    /// rejects the turn.
    async fn append_session_turn(
        &self,
        session_id: Option<&SessionId>,
        turn: SessionTurn,
    ) -> AgentResult<()> {
        if let Some(session_id) = session_id {
            self.session
                .append(session_id, turn)
                .await
                .map_err(|source| AgentError::SessionAppendFailed {
                    session_id: session_id.as_str().to_owned(),
                    source,
                })?;
        }
        Ok(())
    }

    /// Journal the run's terminal event: `AgentFinish` with the finish reason
    /// and iteration count on success, or `AgentError` with the stable code
    /// and message on failure.
    ///
    /// Callers treat this append as best effort and log its failure; it is
    /// not bounded by the run timeout, so a caller that needs bounded
    /// settlement drops the run future.
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::JournalAppendFailed`] when the journal rejects the
    /// event.
    async fn append_terminal_journal_event(
        &self,
        result: &AgentResult<AgentRun>,
    ) -> AgentResult<()> {
        let event = match result {
            Ok(run) => JournalEvent::AgentFinish {
                agent_id: self.id.clone(),
                finish_reason: format!("{:?}", run.finish_reason).to_lowercase(),
                iterations: run.iterations,
            },
            Err(error) => JournalEvent::AgentError {
                agent_id: self.id.clone(),
                code: error.code().to_owned(),
                message: error.to_string(),
            },
        };
        self.journal
            .append(event)
            .await
            .map_err(|source| AgentError::JournalAppendFailed { source })
    }

    /// Open the `invoke_agent` span for one Agent run driven by `prompt`.
    ///
    /// Carries the OpenTelemetry GenAI operation, agent ID, semantic provider
    /// name of the Prompt's effective dispatch target (`Prompt::provider`,
    /// not the request schema's default), and the Prompt's resolved model only; [`record_agent_outcome`] fills `error.type` with the stable
    /// Agent error code when the run fails. No prompt or input payload is
    /// recorded.
    fn invoke_agent_span(&self, prompt: &Prompt) -> Span {
        let prompt = prompt.native();
        info_span!(
            "invoke_agent",
            gen_ai.operation.name = "invoke_agent",
            gen_ai.agent.id = %self.id,
            gen_ai.provider.name = genai_provider_name(&prompt.provider()),
            gen_ai.request.model = prompt.model.as_str(),
            error.r#type = field::Empty,
            otel.status_code = field::Empty,
        )
    }

    /// Journals a `ModelCall` followed by its `ModelResult`.
    ///
    /// # Errors
    ///
    /// Returns `AgentError::JournalAppendFailed` when either append fails; the
    /// result is not appended when the call append fails.
    async fn append_model_journal_call_result(
        &self,
        record: ModelJournalCallRecord<'_>,
    ) -> AgentResult<()> {
        let ModelJournalCallRecord {
            iteration,
            request,
            finish_reason,
            synthetic,
        } = record;
        self.append_model_journal_call(iteration, request).await?;
        self.append_model_journal_result(iteration, finish_reason, synthetic)
            .await
    }

    /// Journals the provider and model of one dispatched request.
    ///
    /// # Errors
    ///
    /// Returns `AgentError::JournalAppendFailed` when the journal rejects the event.
    async fn append_model_journal_call(
        &self,
        iteration: u32,
        request: &ProviderRequest,
    ) -> AgentResult<()> {
        self.journal
            .append(JournalEvent::ModelCall {
                iteration,
                provider: self.prompt.native().provider().to_string(),
                model: request_model(request).unwrap_or_default().to_owned(),
            })
            .await
            .map_err(|source| AgentError::JournalAppendFailed { source })
    }

    /// Journals the finish reason of one model result.
    ///
    /// # Errors
    ///
    /// Returns `AgentError::JournalAppendFailed` when the journal rejects the event.
    async fn append_model_journal_result(
        &self,
        iteration: u32,
        finish_reason: String,
        synthetic: bool,
    ) -> AgentResult<()> {
        self.journal
            .append(JournalEvent::ModelResult {
                iteration,
                finish_reason,
                synthetic,
            })
            .await
            .map_err(|source| AgentError::JournalAppendFailed { source })
    }

    /// Build the callback context for `iteration`, carrying the Agent ID,
    /// optional session ID, a snapshot of `conversation`, and current preflight
    /// context usage.
    fn agent_context_with_session(
        &self,
        session_id: Option<&SessionId>,
        iteration: u32,
        conversation: &Conversation,
        context_usage: Option<skald_spec::ContextUsage>,
    ) -> AgentContext {
        AgentContext {
            agent_id: self.id.clone(),
            session_id: session_id.map(|id| id.as_str().to_owned()),
            iteration,
            conversation: Arc::new(conversation.clone()),
            context_usage,
        }
    }
}

/// Prepared per-run state handed from `run_prompt` into the bounded loop.
///
/// Built once after Prompt rendering and session seeding so `run_loop` owns
/// the conversation it mutates and never re-reads the session.
struct RunLoopInputs<'a> {
    /// Rendered provider request whose messages are replaced each iteration.
    template: ProviderRequest,
    /// Native seed messages prepended to every dispatched conversation.
    seed_messages: Vec<MessageNum>,
    /// Conversation accumulated across model and tool turns.
    conversation: Conversation,
    /// Session whose turn is appended on success, when the run is session-bound.
    session_id: Option<&'a SessionId>,
    /// Resolved model of the Prompt driving the run; the inference span fallback
    /// for request wire shapes that carry no model.
    model: &'a str,
}

/// Everything one run carries from iteration to iteration.
struct LoopState<'a> {
    /// Provider registry every model call of the run uses.
    providers: &'a ProviderRegistry,
    /// Provider of the Agent's Prompt.
    provider: ProviderName,
    /// Session the run's turns are appended to, when it is session-bound.
    session_id: Option<&'a SessionId>,
    /// Resolved model of the Prompt driving the run.
    model: &'a str,
    /// Native seed messages prepended to every dispatched conversation.
    seed_messages: Vec<MessageNum>,
    /// The run's one request: each iteration replaces only its messages, so
    /// tools and the response schema are never copied.
    template: ProviderRequest,
    /// Conversation accumulated across model and tool turns.
    conversation: Conversation,
    /// Whether `before_model` hooks may replace each request.
    hooked: bool,
    /// Check for the schema the outgoing request sends. Without `before_model`
    /// hooks every request sends the template's schema, so its validator is
    /// looked up once per run.
    structured: Option<StructuredOutput>,
    /// Context and compaction usage of this run.
    accounting: ContextAccounting,
    /// The latest schema-valid answer its reviewer sent back, returned if the
    /// budget ends before a later answer replaces it.
    held: Option<Answer>,
}

impl LoopState<'_> {
    /// End the run at `iteration` because a callback aborted it with `error`,
    /// taking the conversation so far.
    fn aborted(&mut self, iteration: u32, error: wyrd_spec::error::WyrdError) -> AgentRun {
        AgentRun {
            output: String::new(),
            final_response: None,
            iterations: iteration + 1,
            finish_reason: FinishReason::CallbackAborted,
            conversation: std::mem::take(&mut self.conversation),
            error: Some(error),
            errors: Vec::new(),
            structured_output: None,
            context_usage: self.accounting.current_usage(),
            compaction_usage: self.accounting.compaction_usage(),
        }
    }
}

/// Inputs bundled for one pending normal call's compaction attempt.
struct CompactionInputs<'a> {
    /// Provider registry used for native compaction, summary fallback, and recounting.
    providers: &'a ProviderRegistry,
    /// Target provider name for the current invocation.
    provider: &'a ProviderName,
    /// Resolved model identifier used for spans and telemetry.
    model: &'a str,
    /// Zero-based loop iteration whose outgoing call triggered compaction.
    iteration: u32,
    /// Preflight usage measured on `prepared_request` before compaction.
    before_usage: ContextUsage,
    /// Final prepared outgoing request that exceeded the trigger or budget.
    prepared_request: &'a ProviderRequest,
    /// Provider request template from which post-compaction requests are rebuilt.
    template: &'a ProviderRequest,
    /// Native seed messages prepended to every dispatched conversation.
    seed_messages: &'a [MessageNum],
    /// Active conversation prior to compaction.
    conversation: &'a Conversation,
    /// Optional session identifier for persisting compaction checkpoints.
    session_id: Option<&'a SessionId>,
    /// Whether `before_model` hooks are registered and must re-run after compaction.
    hooked: bool,
    /// Invocation-scoped context accounting state updated with compaction usage and counts.
    accounting: &'a mut ContextAccounting,
}

/// Committed state produced by a validated compaction.
struct CommittedCompaction {
    /// Compacted conversation replacing the active run conversation.
    conversation: Conversation,
    /// Updated provider request template for subsequent loop iterations.
    template: ProviderRequest,
    /// Optional `before_model`-replaced request to dispatch for the pending call.
    replaced: Option<ProviderRequest>,
}

/// Outcome of [`Agent::compact_for_pending_call`].
enum CompactionOutcome {
    /// A `before_model` hook aborted the rebuilt post-compaction request.
    Aborted(wyrd_spec::error::WyrdError),
    /// Compaction succeeded, recounted within budget, and was journaled/checkpointed.
    Committed(Box<CommittedCompaction>),
}

/// Returns whether a runtime dispatch error is transiently retryable during
/// compaction.
fn runtime_error_retryable(error: &SkaldRuntimeError) -> bool {
    match error {
        SkaldRuntimeError::Provider { source, .. } => provider_error_retryable(source),
        SkaldRuntimeError::ResponseDecode { .. } => true,
        SkaldRuntimeError::ProviderNotRegistered { .. } => false,
    }
}

/// Record the run's stable error code on the current `invoke_agent` span.
fn record_agent_outcome(result: &AgentResult<AgentRun>) {
    if let Err(error) = result {
        record_error(&Span::current(), error.code());
    }
}

/// One model call and its result, journaled together after dispatch.
struct ModelJournalCallRecord<'a> {
    /// Loop iteration that issued the call.
    iteration: u32,
    /// Request whose provider and model are journaled.
    request: &'a ProviderRequest,
    /// Provider finish reason recorded for the result.
    finish_reason: String,
    /// Whether the result was synthesized rather than returned by a provider.
    synthetic: bool,
}

fn replace_seed_user_turn(conversation: &mut Conversation, input: String) {
    if let Some(ConversationTurn::User { content }) = conversation
        .turns
        .iter_mut()
        .rev()
        .find(|turn| matches!(turn, ConversationTurn::User { .. }))
    {
        *content = input;
    }
}

fn request_model(request: &ProviderRequest) -> Option<&str> {
    match request {
        ProviderRequest::OpenAiChatCompletion(request) => Some(&request.model),
        ProviderRequest::OpenAiResponses(request) => Some(&request.model),
        ProviderRequest::OpenAiEmbeddings(request) => Some(&request.model),
        ProviderRequest::AnthropicMessage(request) => Some(&request.model),
        _ => None,
    }
}

fn response_finish_reason(response: &ProviderResponse) -> String {
    match response {
        ProviderResponse::OpenAiChatCompletion(response) => response
            .choices
            .first()
            .and_then(|choice| choice.finish_reason.clone())
            .unwrap_or_else(|| "other".to_owned()),
        ProviderResponse::AnthropicMessage(response) => response.stop_reason.as_ref().map_or_else(
            || "other".to_owned(),
            |reason| format!("{reason:?}").to_lowercase(),
        ),
        ProviderResponse::GeminiGenerateContent(response) => response
            .candidates
            .first()
            .and_then(|candidate| candidate.finish_reason.as_ref())
            .map_or_else(
                || "other".to_owned(),
                |reason| format!("{reason:?}").to_lowercase(),
            ),
        _ => format!("{:?}", response.adapter().finish_reason()).to_lowercase(),
    }
}

/// The assistant text of `response`, empty when it has none.
fn response_text(response: &ProviderResponse) -> String {
    response
        .adapter()
        .text()
        .map(std::borrow::Cow::into_owned)
        .unwrap_or_default()
}

/// The session turn recording the text of `response`, without any exchange.
fn assistant_turn(response: &ProviderResponse) -> SessionTurn {
    SessionTurn {
        role: Role::Assistant,
        content: response_text(response),
        call_id: None,
        media: Vec::new(),
        failed: false,
        exchange: None,
        compaction: None,
    }
}

/// The session turn that lets a later run continue from the compacted
/// `conversation`.
fn checkpoint_turn(method: CompactionMethod, conversation: &Conversation) -> SessionTurn {
    SessionTurn {
        role: Role::System,
        content: String::new(),
        call_id: None,
        media: Vec::new(),
        failed: false,
        exchange: None,
        compaction: Some(SessionCompaction {
            method,
            turns: conversation.turns().to_vec(),
        }),
    }
}
