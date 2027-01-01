---
id: TASK-009
kind: implementation
status: complete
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

Original base `08f60d687f`; `main` at `25287f079e`, with TASK-003, is merged in
`b0972006ee` without conflicts. Tested code revision `fee982d836`; the later
commit changes this file only.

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
  `strict: false` on each function. OpenAI attempts strict mode when it is left
  out, and only non-strict functions are verified here, so a missing `strict` is
  refused. An item closes only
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
  cut one as `error`. Buffered, an answer cut at its limit or by a refusal keeps
  its HTTP 200 body and usage. All four are recorded as failed.
- **Item 3.** `test_stateful_or_unrepresentable_responses_never_reach_anthropic`
  sends 13 refused turns, an item ID in place of a call ID among them, and
  checks code, field and no delivery. Unit tests hold the longer list.
  `test_provider_held_response_state_never_moves_to_another_target` throttles
  calls naming `previous_response_id`, a file as an item, a file in a message,
  a vector store, an image mask, encrypted reasoning, and a compaction without an
  identifier, beside a second capable OpenAI account with
  its own key: each is sent once, paid by the requested account's key. The same
  call with none of these goes to the first account, the second, then Anthropic,
  each with its own key.
- **Item 4.** Open. The Grok and DeepSeek storage checks need TASK-004 and
  TASK-005, so they run at integrated review. The existing OpenAI native
  journeys pass unchanged.
- **Falsification.** Four faults were built into the server: no `store` check,
  a truncated answer reported complete, message parts reversed, and provider
  state not recognized. Six unit tests failed. Of the four journeys, three
  failed; the pinned-state one passed, because Anthropic refuses
  `previous_response_id` by itself. It gained the second OpenAI account and then
  failed on that fault alone. All faults were removed and the extension rebuilt.
- **Review round 1, state references.** A call naming an uploaded file, a vector
  store, a code container, or a reasoning item without its encrypted content now
  stays on the requested deployment, like one naming a stored response. The body
  is read for this only when the plan has another candidate.
- **Review round 1, incomplete answers.** The translated answer carries whether
  the provider cut it short; the engine then records the attempt and call as
  failed after output, as the stream relay does, bills its usage, tries no
  fallback, and still returns it. A native buffered answer's own status is not
  read, as before this task, so a native incomplete answer is still recorded as
  succeeded.
- **Review round 1, falsification.** With both repairs disabled in the server,
  the two unit tests and the two journeys that cover them failed: the
  calls moved to the second account, and the cut answers were recorded as
  succeeded.
- **Review round 2, state references.** Every request type of the installed
  `openai` 3.14.1 was walked for members naming provider state and compared with
  what the Skald contract lets through. Four more now pin a call: an image mask's
  `file_id`, a file cited in a replayed answer's annotations, an MCP `tunnel_id`,
  and `prompt_cache_options.comparison_response_id`. One walk finds the named
  members at any depth and skips a function's `parameters`, the caller's own
  schema. Not pinned: an MCP `connector_id`, which names a public service.
  Refused at ingress, so never routed: item references, shell tools with their
  containers and skills, and computer screenshots.
- **Review round 2, falsification.** Against the extension built before the
  repair, the journey failed on the image mask alone: the call moved to the
  second account.
- **Review round 2, journey order.** A fifth failure in a row starts the
  documented deployment cooldown, so the call that may move now runs first. The
  image mask call is then sent while its account is cooling down, and stays.
- **Review round 3, root cause.** The detector treated a call holding its whole
  conversation as one any account can serve, and looked for reference names at any
  depth. It now classifies each item and tool by its type, which replaces the
  reasoning rule of round 1 and the walk of round 2. Every reasoning and
  compaction item pins its call, with or without an identifier or encrypted
  content; so does a function call or result made by a provider-run program. For a
  tool, offered or listed in `tool_choice.allowed_tools`, only the members that
  tool defines for naming provider state are read. Function schemas and MCP
  `headers` no longer pin a call. Shell containers and skills are read too,
  because `allowed_tools` accepts any definition.
- **Review round 3, effect.** A conversation replaying OpenAI reasoning or
  compaction has no fallback: a failure of its account reaches the caller.
- **Review round 3, falsification.** The unit test failed on the round 2 detector.
  One temporary server build could switch off either classification. With reasoning
  off, and with compaction off, the journey failed because that call reached the
  second account; with neither off it passed. The switch was removed and the
  extension rebuilt.
- **Commands on `fee982d836`, all exit 0.** `mise run dev:test -- wyrd-gateway
  'all()'` (143); `mise run py:setup`, then `test_gateway_openai_client.py` (47,
  in three parts, each under its own Postgres); Clippy with `-D warnings` on all
  targets of `wyrd-gateway`; `fmt:check`; `lint:workspace:governance` on
  `25287f079e`; `docs:check`; `py:lints`; `py:typecheck`; `git diff --check
  origin/main HEAD`. `wyrd-skald-spec`, `wyrd-spec` and `adapter/stream.rs` are
  unchanged, so their evidence and the ingress journey's stand.
- **Commands on `937586cca8`, all exit 0.** `mise run dev:test -- wyrd-gateway
  'all()'` (143) and `-- wyrd-spec 'all()'` (851); `mise run ui:build:spa` and
  `mise run py:setup`, then `test_gateway_openai_client.py` (47, run as three
  parts, each under its own Postgres); Clippy with `-D warnings` on all targets
  of both crates; `fmt:check`; `lint:workspace:governance` on `25287f079e`;
  `docs:check`; `py:lints`; `py:typecheck`; `git diff --check origin/main HEAD`.
  The extension was built at `d53b797b9a`; only the Python test changed after it.
  The ingress journey was not rerun, because `adapter/stream.rs` is unchanged
  since `3e10e30d1e`.
- **Commands on `3e10e30d1e`, before the second merge, all exit 0.** `mise run test:ingress:journey` (the
  Rust, Python and TypeScript traffic and trust controls, and both
  stream-disconnect tests); `test_gateway_openai_client.py` under Postgres on the
  rebuilt extension (47, with the cases of TASK-001, 002, 007 and 011);
  `mise run dev:test -- wyrd-gateway 'all()'` (143),
  `-- wyrd-spec 'test(/gateway::/)'` (25) and `-- wyrd-skald-spec 'all()'` (121);
  `wyrd-server-gateway --lib` (117) and `test:gateway:native:inner` (33) under
  Postgres; `mise run lints`; `fmt:check`; `lint:workspace:governance` on
  `83719c25a0`; `check:deps`; `codegen:check`; `docs:check`; `py:lints`;
  `py:typecheck`; `git diff --check origin/main HEAD`.
- **Commands before the first merge, all exit 0.** On `17bc0a24c8`:
  `py:test:gateway:journey:inner` (118) under Postgres and
  `test:principals:integration` (185 in 13 test runs, plus 2 migration checks).
  The repairs changed no served schema.
- **Baseline.** No base comparison was needed: no required check still fails.
  Two gate failures were fixed on the way: Clippy's line cap on new tests, and
  governance on test files an earlier form of the repair had touched.
- **Not run.** TypeScript, Vault, CLI and MCP gateway journeys; live suppliers.
  Backpressure and cancellation reuse TASK-001's evidence for the shared relay.
