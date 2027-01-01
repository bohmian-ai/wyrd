---
id: TASK-006
kind: implementation
status: review
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-004, REQ-005, REQ-009, REQ-010]
depends_on: [TASK-004]
---

# Serve Mistral and Meta Muse over shared Chat

[Phase 4](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Use [TASK-004 setup and common proof](TASK-004-deepseek.md#binding-proof).
Extend wyrd-spec adapter choices and wyrd-gateway providers/ over the
shared OpenAI Chat consumer and receiver. Keep separate
bindings, model restrictions and activation evidence. Coordinate common
adapter and schema edits with TASK-005. No dependency on Grok or new
protocol, endpoint override or generic compatible expansion.

## Acceptance

1. Apply the common binding proof to mistral with builtin:mistral and
   mistral-large-4-0 at api.mistral.ai/v1/chat/completions. Complete
   a streamed local function and result round trip. Check returned IDs,
   final usage and the actual mistral-large-4 catalog matching rule.
   A similar identifier outside that rule cannot inherit the price.
2. Apply the same proof to meta with builtin:meta and muse-spark-1.3
   at api.meta.ai/v1/chat/completions. Observe streamed text and usage.
   Refuse stop before dispatch and expose no inherited Responses path.
   Verify a direct Meta call cannot use a similarly named Google price.
3. Verify each model's independent discovery, credentials and restrictions.
   Neither supplier changes the other or existing native Chat. Keep both
   under TASK-004 writer and rollback proof. Require written Meta authorization
   before
   external activation even for BYOK. Keep absent permission visible.

## Verification

Run dev:test on wyrd-gateway pricing and provider checks. Select the
TASK-004 administration lanes and Python OpenAI lane for both adapters.
Run test:principals:integration for served schema changes. Reuse shared
Chat conversion, setup atomicity and settlement proof.
Inspect generated contracts for both provider choices. Carry independent
live qualification rows forward without contacting suppliers.

Apply shared file and Clippy caps, open baseline and evidence rules.

## Execution record

Base: `2d5fbc8abde94517d2393f17e4b20b42b0fed2a0`. Pinned reader:
`25287f079e5e89c937bc017d795c652301a009ee`. Final code commit:
`a59646734edc91a78d6b61d614c6a3279bbf3918`; later commits change this file only.

- **Meta authorization is absent.** Meta's terms forbid access through a gateway
  or proxy unless Meta authorizes it in writing, also with a tenant's own key. No
  such authorization is held or recorded here, so external activation is not
  permitted. The setup guide says to get it first, the adapter's documentation
  repeats it, and `wyrd init` never offers Meta. Wyrd does not check for it.
- **Design.** `mistral` and `meta` leave the list of read-only identities; only
  Grok stays on it. Each has its own binding over the shared Chat owner, Chat
  Completions only and bearer only. DeepSeek now shares their credential and
  client helpers, unchanged in behaviour.
- **Item 1, Mistral.** Its request schema is closed and has no `stream_options`,
  which stock clients send, so the binding withholds it and refuses any option
  other than `include_usage`. `test_openai_client_finishes_a_mistral_tool_turn`
  completes the streamed function and result round trip with returned IDs and
  final usage. `mistral_and_meta_are_priced_by_their_own_match_rules` resolves
  `mistral-large-4-0` through the `mistral-large-4` record and leaves similar
  identifiers unpriced.
- **Item 2, Meta.** The binding refuses `stop` before dispatch; a unit test shows
  OpenAI, DeepSeek, Mistral and compatible deployments still accept it. Responses
  is refused. `test_openai_client_reads_bounded_meta_text` covers text and usage.
  The price test covers the Google record of the same model name in both
  directions.
- **Item 3, isolation.** `mistral_and_meta_stay_apart` covers discovery, crossed
  credentials, each supplier's own rotation with a reload and a restart,
  revocation, restrictions and a second tenant.
  `mistral_and_meta_calls_cost_their_own_price` records a tenant price for each
  supplier in turn and checks that the other's cost does not move,
  and `mistral_and_meta_on_a_tenants_own_keys_are_never_debited` zero credit.
  Unit tests beside each binding pin the production HTTPS destinations.
- **Failed streams.** Mistral can finish a choice with `finish_reason: "error"`
  and still send `[DONE]`. The shared Chat stream owner now records such a stream
  as failed with its final usage, for every Chat Completions supplier. The caller
  receives the same bytes as before.
  `a_chat_stream_that_finishes_with_error_ends_failed` covers usage on the same
  chunk or one of its own, several choices and the ordinary finish reasons, and
  fails without the fix.
  `test_a_mistral_stream_that_finishes_with_error_is_recorded_as_failed` checks
  the stored call and its one attempt while a fallback model stands ready.
- **Served contract.** `deployment_writes_publish_the_mistral_and_meta_adapters`
  reads the served OpenAPI document: both deployment writes admit the two adapters
  by name alone, Meta's carries the authorization caveat, and Grok's still says it
  is refused.
- **Setup.** `mistral_and_meta_are_put_without_a_document` and
  `test_installed_cli_gateway_setup` cover both adapters.
- **Cutover.**
  `mise run test:gateway:cutover 25287f079e a59646734e --enabled deepseek,mistral,meta`
  passed. Record:
  `target/cutover/record-25287f079e-a59646734e-deepseek+meta+mistral-passed.json`,
  SHA-256 `93ab6fe00891204c63a1ec3e8975201f91f4e9c31d539d6e3e5581739fb518e6`.

### Limitations

- No live Mistral or Meta key or network was used. Both live qualification rows
  stay open.
- Mistral documents no `max_completion_tokens`. It is passed on unchanged, and
  the guide says to use `max_tokens`.
- Mistral does not count audio tokens in its prompt tokens. A total that does not
  add up leaves usage unknown.
- A buffered Chat answer whose finish reason is `error` is still recorded as
  succeeded, as before this change: the relay does not judge native buffered
  answers.
- Neither supplier documents a maximum output or a pinned revision for its model,
  so discovery reports both as unknown.

### Checks

On the final code commit, or for Clippy on the identical tree just before it was
committed:

| Check | Result |
|---|---|
| Library tests of `wyrd-gateway` | 170 passed |
| Rust journeys `chat_suppliers::` | 3 passed |
| `test_gateway_openai_client.py`, after `py:setup` | 92 passed |
| `test:principals:integration`, with the served contract test | passed |
| `test:gateway:cutover` | passed |
| Clippy `-D warnings`, all features and targets, of `wyrd-gateway`, `wyrd-cli`, `wyrd-testing` | passed |
| `fmt:check`, `py:format:check`, `py:lints`, `py:typecheck` | passed |
| `lint:workspace:governance` (base `2d5fbc8abd`) | passed |
| `git diff --check 2d5fbc8abd HEAD` | clean |

On `a2f0719e71`, and not repeated because the review fixes do not change what they
cover:

| Check | Result |
|---|---|
| Library tests of `wyrd-spec` and `wyrd-server-gateway`, with PG | 852 and 118 passed |
| Rust journeys `identities::`, `deepseek::`, `resilience::` | 13 passed |
| CLI `gateway_server_journey` | 6 passed |
| `test_gateway_admin.py` | 11 passed |
| `test:local-dev:journey`, run because `init.rs` and installed CLI behaviour changed | passed |
| Clippy of `wyrd-spec` and `wyrd-server-gateway` | passed |
| `codegen:check`, `docs:check` | passed |

### Baseline

Clippy on `faaac5d314` reported four `large_futures` errors in untouched
`wyrd-testing` tests. The base passes the same targets, so this change caused
them: two more endpoints grew the test server's builder past the limit. The
builder now boxes its endpoints, as it already boxes its price catalog. No other
check failed on the final code, so no other base comparison was needed.
