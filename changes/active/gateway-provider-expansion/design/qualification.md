# Provider and client qualification

Approved qualification baseline for [gateway provider expansion](notes.md) · 2026-12-31

These are required acceptance targets based on supplier documentation,
the repository and the current price feed. Local CLI results appear below. No live calls, entitlements or
region approvals are claimed. Exact
customer models, locations and channels remain a separate [launch record](../../../initiatives/gateway-access/design.md#customer-acceptance).
A different member of a model family cannot satisfy a required row.

## Routes

Qualify text input, explicit output bounds, buffered and streamed completion,
native error handling and terminal usage for each generative route below.
Test tools through a complete local call and return wherever listed.
Deployment names are examples. Preserve the upstream model ID exactly.
The four new bindings use supplier bearer credentials over HTTPS and
the shared OpenAI wire implementation with the variations below.

| Qualified address | Required client path and distinct evidence |
|---|---|
| [anthropic/claude-sonnet-4-6](https://platform.claude.com/docs/en/models/sonnet-4-6/overview) | Native Messages, translated Chat and stateless Responses. Prove streamed tools, keyed results, closed schema, truncated and refused output. [Messages events](https://platform.claude.com/docs/en/build-with-claude/streaming) carry partial JSON by content block. Verify text preceding a call does not shift its Chat tool index. |
| [gemini/gemini-3.5-flash](https://ai.google.dev/gemini-api/docs/function-calling) | Native GenerateContent and translated Chat with tools. Verify Developer API key, SSE request, parallel calls and signed history. |
| [vertex/gemini-3.5-flash](https://docs.cloud.google.com/gemini/platform/models/gemini/3-5-flash) | Same workflows on a separately authorized project and location with issued bearer. Confirm project path and usage independently. |
| [openai/gpt-5.4](https://developers.openai.com/api/docs/guides/latest-model?model=gpt-5.4) | Native Chat and Responses. Exercise strict function parameters, JSON mode versus strict schema, image input and explicit reasoning effort separately. Verify reported reasoning tokens are counted once. |
| [jev/jev-1.16.0](https://docs.typesafe.ai/models) | Existing SystemOne and constrained Chat question mapping only. Reuse buffered keyed-answer evidence. No invented generative stream. |
| [deepseek/deepseek-flash](https://api-docs.deepseek.com/api/create-chat-completion/) | `https://api.deepseek.com/chat/completions` and [`/responses`](https://api-docs.deepseek.com/guides/responses_api/). Verify function history, cached versus uncached input and completed versus failed streams. Responses is stateless. Omit unsupported upstream `store` for false or absent, reject true and stored continuations. No beta FIM or Anthropic route. |
| [grok/grok-4.7](https://docs.grok.com/developers/quickstart) | `https://api.grok.com/v1/responses` only. Require explicit false for [storage](https://docs.grok.com/developers/rest-api-reference/inference/responses) and assert it upstream because omission defaults to true. Reject stored state and paid server tools. Storage disabled does not establish zero retention. |
| [mistral/mistral-large-4-0](https://docs.mistral.ai/models/mistral-large-4-0) | [Chat](https://docs.mistral.ai/inference/conversations/chat-completion) at `https://api.mistral.ai/v1/chat/completions`, streamed tool calls, returned IDs and terminal usage. Prefer Large 4 because [Large 3](https://docs.mistral.ai/models) was deprecated October 31, 2026 and retires April 30, 2027. |
| [meta/muse-spark-1.3](https://dev.meta.ai/docs/cookbook/quickstart-chat-completions) | `https://api.meta.ai/v1/chat/completions`. Verify streamed text and model-specific rejection of `stop`. No inherited Responses claim. Require [written authorization](https://dev.meta.ai/legal/terms-of-service) for the intended gateway use before external activation, including BYOK. |

**Google follow-up is the hard case.** The [current translator](../../../../crates/wyrd/wyrd-gateway/src/protocols/google/mod.rs)
reconstructs calls with no signature. [Gemini 3](https://docs.cloud.google.com/gemini/platform/models/start/get-started-with-gemini-3)
can require the original signed part, including the first parallel call.
Use [Google's OpenAI extension](https://docs.cloud.google.com/gemini/platform/models/migrate/openai)
on the corresponding tool call (`extra_content.google.thought_signature`).
Return it with that call and accept it unchanged on replay. Never reconstruct
or log it, attach it to another call, cache conversation state or bypass
validation. Preserve provider IDs. When absent, assign a turn-local unique
Chat ID and resolve the result from replayed history. The [SDK replay experiment](experiments.md#google-signed-replay)
preserved the extension. Verify the full gateway round trip including
indices and nullable SDK fields. Do not invent a
different model ID, success event or server-held conversation.

**Pricing.** The [genai-prices feed](https://raw.githubusercontent.com/pydantic/genai-prices/main/prices/new_data/v2/data_slim.json)
checked December 31 lists `deepseek`, `x-ai`, `mistral` and `meta` for
the four direct suppliers. The Mistral record `mistral-large-4` explicitly
matches `mistral-large-4-0`. Test the actual resolver against this rule,
not a hardcoded alias. Confirm the exact supplier, effective window and
all billable dimensions. A matching model under Google does not price
a direct Meta or Grok call. Preserve unknowns if schedules or units cannot
be represented. Never substitute the feed for [published rates](../../managed-inference-billing/design/notes.md#scheduled-model-prices).

## Client acceptance

[Baseline](early-qualification.md) · [Targeted experiments](experiments.md)

[CLI research, approved checks and P1 dependencies](coding-clients.md)

Use the [Python lock](../../../../sdks/wyrd-sdk-python/uv.lock) versions
`openai==3.14.1`, `anthropic==1.6.0` and `google-genai==2.30.1`. Reuse
[stock client journeys](../../../../sdks/wyrd-sdk-python/tests/integration/gateway/test_gateway_native_clients.py).
The three pinned versions below were verified from local CLI version output.

| Client | Configuration and required route |
|---|---|
| [Claude Code 2.1.354](https://code.claude.com/docs/en/llm-gateway-protocol) | Set `ANTHROPIC_BASE_URL` to the Wyrd origin, use a Wyrd key in `ANTHROPIC_API_KEY` and select the Anthropic address above. Observe Messages, required version and beta headers and any secondary model. The guide marks token counting optional. Test whether its absence breaks this journey. |
| [Codex CLI 0.180.0](https://developers.openai.com/codex/config-reference) | Select a custom provider with Wyrd `/v1` base, Wyrd key via `env_key`, HTTP Responses and the OpenAI address above. Set top-level `web_search = "disabled"`. Verify namespaces, tool items, cancellation and summary calls. |
| [Antigravity CLI 1.6.7](https://antigravity.google/docs/install/?tab=cli) | Set `modelProvider` to `gemini`, the base URL to Wyrd and the API key to the Wyrd key. Use the [tested settings and invocation](early-qualification.md#antigravity-cli-167). Require native GenerateContent tool replay and cancellation. |

Run the unmodified binary in an isolated profile with no supplier credentials.
Ask it to read a temporary file using a local tool and report a unique value
known only from the file. Observe the actual tool result at the next
upstream turn and the final answer. Cancel another active stream and observe
upstream closure. Capture all inference destinations, headers with secrets
redacted, secondary models and auxiliary calls. Direct supplier access,
an unqualified address or a simulated tool result fails the journey.
A required count or compaction call joins P0 only for that client, with
its real payload, authorization, state affinity, limits and cost. No dummy
success or guessed token count. If a client cannot address Wyrd using its
documented settings, report the incompatibility before changing scope.

## Publication rule

Record date, client build, supplier channel, model and returned revision,
location, dialect, options, stream mode, observed request and terminal
outcome, normalized usage, applicable price and sanitized evidence. Link
controlled tests separately from authorized live results. A changed
revision or client requires requalification of affected claims. Withhold
missing combinations and keep required rows open. Operator approval is
independent of OSS support. [Customer acceptance](../../../initiatives/gateway-access/roadmap.md#p0-managed-access-and-compatibility)
also requires a funded keyless workspace, a second isolated workspace and
verified debits across every contracted row.
