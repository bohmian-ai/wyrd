---
id: TASK-001
kind: implementation
status: review
spec: SPEC-gateway-provider-expansion
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-005, REQ-009, REQ-010]
depends_on: []
---

# Finish an Anthropic tool turn from OpenAI Chat

[Phase 1](../design/notes.md#first-useful-result) · [Approved contract](../spec.md)

The stock OpenAI Python client can execute a local function and obtain a
final answer. Today protocols/openai/chat.rs rejects tools while streaming.
Extend wyrd-spec deployment eligibility and wyrd-gateway routing with the
first verified combination. Keep conversion with protocols/anthropic,
bounded relay with adapter and settlement with GatewayInvocation.
No blanket relaxation for Google, discovery route or new provider here.

## Acceptance

1. Extend test_gateway_openai_client.py on WyrdTestServer. Select the permitted
   claude-sonnet-4-6 address from /v1/models. Request a function, output bound,
   streaming and usage. Check Messages inputs and real SDK events including
   leading text, fragmented JSON, stable index, name, ID and tool finish.
   Run the function locally. Observe matching result and original ID upstream
   on replay, final answer, terminal usage and attributed Bifrost evidence.
   Exercise two calls with interleaved argument fragments at the conversion
   boundary and reverse-order results through the client. Inspect both
   upstream bodies and SDK indices for crossed arguments or result IDs.
   Use valid supplier event ordering on the real journey. Extend the
   existing Chat cases for this exact model with bounded buffered and
   streamed text, terminal usage and a supplier error. Check the Messages
   path, unqualified model and supplier-only auth at the receiver.
2. Keep zero dispatch for an unsupported combination in the existing refusal
   test. Verify duplicate or mismatched history fails before dispatch. At
   the conversion owner check forced choice, multiple calls and parallel
   permission separately. Verify the chosen name upstream for supported
   choice and zero traffic for unsupported settings. Preserve native refusal
   and incomplete outcomes. Broken fragments, truncation, length stop and
   missing terminal events cannot produce a successful tool finish.
3. Distinguish pre-output throttle, upstream loss after a tool fragment
   and explicit client disconnect. A cut stream cannot report success.
   On a retryable throttle verify the next eligible unpinned target
   serves the request, a pinned call stays pinned and cooldown excludes
   the throttled target. Capture all attempts against the configured
   deadline. Verify no ambiguous retry, visible replay, payer switch or leaked
   details. Check upstream closure, released reservation and actual usage delta
   once per billable call independently of captured row count.
4. Execution record. Base `ac4bfb164cc16717075818b78dcfbfdf299948ec`,
   tested code revision `b87c6389b268ffa4ec8f721671513a2fe892065f`. Later
   commits change this file only.
   - **Item 1.** `test_openai_client_finishes_a_streamed_anthropic_tool_turn`
     selects the address from `/v1/models`, receives leading text and two
     fragmented calls, runs the function, replays results in reverse order,
     and checks SDK indices, IDs, usage, both Messages bodies and both Bifrost
     rows. The existing backend case now also covers the exact model.
     `test_supplier_refusal_reaches_the_caller_once` covers the supplier error.
     `interleaved_calls_keep_their_own_index_and_arguments` covers interleaving.
   - **Item 2.** The existing refusal test is unchanged and passes.
     `test_mismatched_tool_history_is_refused_without_dispatch` shows zero
     deliveries. At the conversion owner:
     `tool_choice_and_parallel_permission_translate_separately`,
     `unverified_streamed_tool_requests_are_refused`,
     `history_pairs_every_call_with_one_result`,
     `broken_tool_streams_never_finish` and
     `length_and_refusal_inside_a_call_keep_their_outcome`.
   - **Item 3.** `test_throttled_tool_stream_moves_to_the_next_eligible_model`
     checks both attempts, the skipped unverified model and cooldown.
     `test_lost_tool_stream_fails_without_a_finish_or_a_retry` and
     `test_disconnecting_during_a_tool_call_closes_the_supplier_stream` check
     single dispatch, upstream closure, the released concurrency slot and,
     through quota status, one request and the reported tokens for the next
     call. A lost or abandoned stream has no final usage, so its token
     reservation is not asserted. Pinning and the shared deadline are proved in
     `a_throttled_pin_never_moves_and_fallbacks_share_the_deadline`, because
     Chat over HTTP cannot pin a deployment.
   - **Commands, all exit 0.** `mise run dev:test -- wyrd-gateway 'all()'`
     (102 passed), `-- wyrd-spec 'test(/^gateway::/)'` (24 passed),
     `-- wyrd-skald-spec 'test(/openai_chat/)'` (11 passed);
     `mise run test:ingress:journey` (all controls passed, includes `py:setup`);
     `test_gateway_openai_client.py` under
     `scripts/postgres/with-test-postgres.sh` after `db:migrate:all:inner`
     (19 passed); `mise exec -- cargo clippy --locked -p wyrd-skald-spec
     -p wyrd-spec -p wyrd-gateway --all-features --all-targets -- -D warnings`;
     `fmt:check`, `lint:workspace:governance`, `check:deps`, `codegen:check`,
     `py:lints`, `py:typecheck`; `git diff --check`.
   - **Baseline.** No base run was made: no required check failed on the final
     revision, so there was nothing to compare. Clippy and type findings met
     during the work were in new code and were fixed.
   - **Limits.** The supplier is the local mock. No live supplier call was made.

## Verification

Run dev:test for affected wyrd-gateway Chat, routing and stream cases
and the Python OpenAI lane below. Reuse unchanged relay proof. TASK-010 owns
exact-model native Messages. TASK-002 adds discovery selection to this same journey.

## Shared delivery rules

Apply to every charter in this directory. Follow [revision 1](../spec.md)
and its [phase order](../design/notes.md#delivery-plan). Land the packet
with the first slice or earlier. Merge and verify prerequisites before
dependent rollout. Phase barriers are 001 → 002 → 003 → 004 → {005,006}
→ 007 → {008,009} → {010,011,012}. Finish each group before the next.
Check phase completion before marking any task ready. Metadata lists
direct inputs only. Within a phase, common files
constrain simultaneous edits without creating new behavior dependencies.
Coordinate shared fixtures,
generated contracts and packet entries. Serialize Cargo on a shared target.

- Keep [existing ownership](../../../completed/2026/gateway-architecture.md#gateway-source-layout),
  static dispatch including fixtures and prepared, borrowed execution.
  Review hot-path waits, credentials, admission and asynchronous capture
  against REQ-009/010. No new waits, migrations, registries or crates.
  Gateway Rust files ≤2,500 physical lines. Workspace Clippy caps are 100
  function lines, 7 arguments and cognitive complexity 25. No suppressions.
- Use [verification stages](../../../../TESTING.md#which-lane-do-i-run).
  Baselines open. Pin base and candidate, compare identical failing cases
  and diagnostics under equivalent conditions. Justify fixture edits and
  preserve trigger, pressure, result and assertion strength. Inspect changed
  assertions and production Rustdoc. Append [execution evidence](../../../implementation-execution.md#execution-record)
  to the same numbered list. Never credit skips or missing prerequisites.
- Through mise run affected dev:test or exact nextest targets, fmt:check,
  one Clippy invocation over affected targets/features with warnings denied,
  lint:workspace:governance, applicable check:deps, codegen:check and language checks.
  Run test:principals:integration for served OpenAPI changes. Follow directory
  rules. Use current SDK builds, repository Postgres and real server for
  surface journeys. Preserve ignored selectors, migrations and environment
  from [mise tasks](../../../../mise.toml). Python gateway journeys use
  py:setup and focused integration pytest under that lifecycle. Select
  test_gateway_openai_client.py for OpenAI and test_gateway_native_clients.py
  for native clients under tests/integration/gateway. Use the affected
  cases from py:test:gateway:journey:inner. Native alone misses Chat.
  For Rust HTTP use wyrd-testing --test gateway with the provider key,
  journey profile and ignored selection of test:gateway:native:inner.
  For server PG use targeted nextest --lib on wyrd-server-gateway
  under repository Postgres. Do not run inner tasks unprovisioned.
  Run py:lints and py:typecheck for Python SDK changes. Use docs:check
  for site changes per docs/AGENTS.md. Credit equivalent evidence once.
- After ingress or streaming edits run test:ingress:journey with Caddy
  per TESTING.md. Reuse valid results at integration. This covers public
  HTTPS and disconnects, leaving inference relay proof with its owner.
- At integration cover test:gateway:journey once or equivalent selected
  results including Vault, SDKs, HTTP, CLI and MCP. gate:rust:gateway alone
  omits SDK coverage. Verify coding binaries separately. Check all ten
  requirements together including final file sizes, dispatcher and public
  schemas. Run selected CI aggregates on their normal triggers. Keep [live claims](../design/qualification.md#publication-rule)
  separate, withhold unverified combinations and keep required rows open.
  No benchmarks, production activation or supplier calls authorized here.
