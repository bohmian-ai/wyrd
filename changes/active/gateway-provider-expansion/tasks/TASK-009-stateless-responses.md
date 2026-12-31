---
id: TASK-009
kind: implementation
status: review
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-002, REQ-005, REQ-007, REQ-009, REQ-010]
depends_on: [TASK-002]
---

# Complete caller-replayed Responses through Anthropic

[Phase 6](../design/notes.md#delivery-plan) · [Spec](../spec.md) · [Shared delivery rules](TASK-001-streamed-tools.md#shared-delivery-rules)

Use TASK-002 eligibility and TASK-001 Messages tool semantics.
Extend existing Responses wire and gateway protocol
selection to reach Anthropic Messages. Keep existing native state pinned.
TASK-008 shares conversion and tests but adds no required state machinery.
No hosted continuation, lossy Chat intermediate or new storage.

## Acceptance

1. Discover the stateless combination for claude-sonnet-4-6. Through
   stock Responses send store=false, explicit output bound, instructions,
   ordered text items and functions. Check the exact Messages payload,
   buffered answer, and streamed item order, IDs, argument fragments,
   finish event and terminal usage. For this exact model include bounded
   streamed text and a supplier error. Inspect the Messages path, stripped
   model prefix and supplier-only auth.
2. Execute the function locally and replay full history with its matching
   result. Verify the upstream association and final answer using only
   supplied history. Detect mixed item and call IDs. Inspect accounting
   for each billable call. A failed terminal event cannot report success.
3. Exercise absent or true store, stored references, background work,
   hosted tools, unrepresentable items and invalid result history. Verify
   stable errors and zero dispatch for refused translations. Protect
   pinned native state against cross-target retry or fallback.
4. At integration with TASK-004 and TASK-005 check existing OpenAI,
   Grok and DeepSeek storage rules independently.
   Reuse unchanged native storage proof. Protocol names alone cannot
   enable translation.

## Verification

Run dev:test on wyrd-skald-spec and wyrd-gateway for Responses, Messages,
routing and events. Run the Python OpenAI lane for the translated lifecycle
and codegen:check for changed contracts. Reuse TASK-001 backpressure
and cancellation evidence where the same code is exercised.
Coordinate Responses input and event shapes with
TASK-011. Integrated storage checks need both phase 3 and 4 bindings.

Apply shared file and Clippy caps, open baseline and evidence rules.

## Execution record

Base `08f60d687f`. Tested code revision `98ecb72c25`; the later commit changes
this file only.

- **Design.** Responses converts to Messages directly, in
  `wyrd-gateway/src/protocols/anthropic/responses.rs`. `Wire::dialects` still
  decides eligibility, and the reviewed facts in
  `wyrd-spec/src/gateway/deployment.rs` add one Responses combination, for
  `claude-sonnet-4-6` only. An unreviewed Anthropic model lists no Responses
  and refuses them. Chat and Responses share one call and result pairing check
  and one Anthropic stream state machine. No Skald wire type, storage or
  migration changed, so typed namespaces keep their contract.
- **Contract.** `GatewayFeature` gains `stored_output` and `stateless_replay`,
  which changes the served OpenAPI schema. On Anthropic, Chat discovery now also
  lists `stored_output` as refused.
- **Caller rules.** Anthropic needs `store: false`, `max_output_tokens`, and
  `strict: false` on each function. Responses functions are strict by default,
  so a missing `strict` is refused rather than weakened. An item closes only
  once another block opens or the answer stops, so a truncated call never looks
  runnable.
- **Item 1.** `test_openai_client_replays_a_stateless_responses_tool_turn`
  finds the model by its combination, streams two calls, and checks the exact
  Messages bodies, path, model, keys, item order, IDs, fragments, finish event
  and usage. The buffered answer is its second call.
  `test_unfinished_stateless_responses_never_complete` covers bounded streamed
  text and a supplier error.
- **Item 2.** The first journey runs the functions locally and replays the SDK's
  own output items with results in reverse order. Usage and limits count both
  calls. The second journey ends a bounded answer as `response.incomplete` and a
  cut one as `error`; both are recorded as failed.
- **Item 3.** `test_stateful_or_unrepresentable_responses_never_reach_anthropic`
  sends 13 refused turns, an item ID in place of a call ID among them, and
  checks code, field and no delivery. Unit tests hold the longer list.
  `test_provider_held_response_state_never_moves_to_another_target` throttles a
  call naming `previous_response_id` beside a second capable OpenAI account: it
  is sent once. The same call without that reference moves on, to Anthropic.
- **Item 4.** Open. The Grok and DeepSeek storage checks need TASK-004 and
  TASK-005, so they run at integrated review. The existing OpenAI native
  journeys pass unchanged.
- **Falsification.** Four faults were built into the server: no `store` check,
  a truncated answer reported complete, message parts reversed, and provider
  state not recognized. Six unit tests failed. Of the four journeys, three
  failed; the pinned-state one passed, because Anthropic refuses
  `previous_response_id` by itself. It gained the second OpenAI account and then
  failed on that fault alone. All faults were removed and the extension rebuilt.
- **Commands on the tested code revision, all exit 0.** `mise run py:setup`;
  `test_gateway_openai_client.py` under Postgres (33); `py:lints`,
  `py:typecheck`.
- **Commands on `df66fef243`, which differs only in one Python test, all exit 0.**
  `mise run dev:test -- wyrd-gateway 'all()'` (134); `mise run lints`;
  `fmt:check`.
- **Commands on `17bc0a24c8`, which differs from that only in one split Rust
  test, all exit 0.** `mise run dev:test -- wyrd-skald-spec 'all()'` (120) and
  `-- wyrd-spec 'test(/gateway::/)'` (25); `check:deps`, `docs:check`,
  `codegen:check`, `lint:workspace:governance`; `test:gateway:native:inner` (33)
  and `py:test:gateway:journey:inner` (118) under Postgres;
  `test:principals:integration` (185 in 13 test runs, plus 2 migration checks).
- **Baseline.** No base comparison was needed: no required check still fails.
  The one gate failure, Clippy's line cap on a new test, was fixed by splitting
  that test. Three existing capability unit tests failed on the first candidate
  and were updated to the new contract.
- **Not run.** TypeScript, Vault, CLI and MCP gateway journeys; live suppliers.
  Backpressure and cancellation reuse TASK-001's evidence for the shared relay.
