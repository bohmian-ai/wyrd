---
id: TASK-001
kind: implementation
status: complete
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
   tested code revision `620fad39a0f07d09c80b5d5c67618ec66ed1b73d`. Later
   commits change this file only. Remediation rounds 1 to 5 are included.
   - **Item 1.** `test_openai_client_finishes_a_streamed_anthropic_tool_turn`
     selects the address from `/v1/models`, receives leading text and two
     fragmented calls, runs the function and replays results in reverse
     order. It checks SDK indices, IDs, usage, both Messages bodies with
     roles and leading text, the payer key, both Bifrost rows and the exact
     request and token count of each call. The backend case also covers the
     exact model. `test_supplier_refusal_reaches_the_caller_once` checks the
     refused delivery's model, bound and key.
     `interleaved_calls_keep_their_own_index_and_arguments` covers interleaving.
   - **Item 2.** The existing refusal test is unchanged.
     `test_malformed_tool_history_is_refused_without_dispatch` runs with an
     eligible OpenAI fallback: mismatched results, broken calls, tool members
     on a user message, assistant media beside a call and mixed, missing or
     null results are each refused by field with zero deliveries, and a valid
     history then reaches that fallback. `chat::history` alone decides whether
     a history is valid; a target only decides whether it can represent it.
     `message_content_is_judged_by_its_role` and
     `tool_members_are_judged_by_role_shape_and_pairing` state each verdict
     and require it of compact and decoded bodies alike.
     `an_assistant_message_says_one_thing` covers an assistant message with
     nothing to say and a refusal beside text or another refusal. Chat
     Completions allows text parts or exactly one refusal part. The planner case is
     `malformed_tool_history_never_moves_to_a_native_fallback`: each malformed
     turn alone, after and before a valid custom call, for verified and
     unverified models, with native-first controls. Valid custom calls and user
     images still reach the fallback there; HTTP ingress refuses custom calls
     earlier. `tool_results_are_sent_as_written_or_refused` covers standalone
     preparation. Over HTTP
     dispatch, `tool_choice_and_parallel_permission_translate_separately`
     reads the forced name upstream, and
     `unverified_streamed_tool_requests_are_refused` and
     `history_pairs_every_call_with_one_result` show zero requests.
     `broken_tool_streams_never_finish` covers block reuse, unknown and
     repeated ends, a second `message_start` and unrepresentable arguments.
     `only_arguments_that_replay_unchanged_are_accepted` pins the shared rule.
     `length_and_refusal_inside_a_call_keep_their_outcome` keeps partial ends.
   - **Item 3.** `test_throttled_tool_stream_moves_to_the_next_eligible_model`
     checks both attempts, each payer key, cooldown, the count of every call
     and the usage of every attempt and call in Bifrost. `test_lost_tool_stream_fails_without_a_finish_or_a_retry` and
     `test_disconnecting_during_a_tool_call_closes_the_supplier_stream` prove
     the fragment arrived first, then one dispatch, upstream closure, the
     kept token reservation and the released slot. Unknown consumption fails.
     `test_tool_stream_without_final_usage_reports_and_settles_none` and
     `missing_or_malformed_final_usage_stays_unknown` cover absent usage,
     usage on a `ping` and an overflowing total.
     `overflowing_provider_counts_are_unknown_everywhere` holds the caller's
     usage and accounting to one rule.
     `a_throttled_pin_never_moves_and_fallbacks_share_the_deadline` spends
     two seconds before the retry. Chat over HTTP cannot pin a deployment.
     Memory: `argument_text_grows_to_the_bound_and_never_past_it`,
     `an_ended_call_returns_its_spare_room`,
     `kept_tool_arguments_are_charged_until_the_stream_ends` and
     `many_empty_calls_finish_under_constrained_memory`.
   - **Commands, all exit 0.** `mise run dev:test -- wyrd-gateway 'all()'`
     (114 passed), `-- wyrd-spec 'test(/^gateway::/)'` (24 passed),
     `-- wyrd-skald-spec 'test(/openai_chat/)'` (11 passed);
     `mise run test:ingress:journey` (all controls passed, includes `py:setup`; run at
     `bf6e29f3d8`; relay and ingress code are unchanged since);
     `test_gateway_openai_client.py` under
     `scripts/postgres/with-test-postgres.sh` after `db:migrate:all:inner`
     (20 passed); `mise exec -- cargo clippy --locked -p wyrd-skald-spec
     -p wyrd-spec -p wyrd-gateway --all-features --all-targets -- -D warnings`;
     `fmt:check`, `lint:workspace:governance`, `check:deps`, `codegen:check`,
     `py:lints`, `py:typecheck`; `git diff --check`.
     The two spec lanes, `check:deps` and `codegen:check` ran at `85517c4a06`;
     rounds 3 to 5 changed no spec, dependency or generated file. The Python
     lanes ran at `1b2566cb5a`; round 5 changed only gateway history validation,
     its Rust tests and rustdoc.
   - **Falsification.** Removing, one at a time, the planner's history check,
     the block-index check, the argument decode, the provisional-usage rule or
     the growth bound failed the matching unit test in round 1. Round 2 did the
     same for the planner's argument check, its refusal of unreadable calls, the
     usage event types and the total's overflow check. Round 3 did it for the
     role, empty-name, empty-identifier and empty-list rules. Round 4 did it for
     planner validation, standalone validation, result content, messages after a
     custom call and positional objects, and round 5 for silent assistant
     messages and refusal combinations.
   - **Complexity lints.** Every new or edited `src/` Rust file warns on
     cognitive complexity and function length. Child modules inherit that, so
     long tests in the capture, Google and Jev modules were split as well.
   - **Baseline.** No base run was made: no required check failed on the
     tested revision, so there was nothing to compare.
   - **Limits.** The supplier is the local mock. No live supplier call was made.

## Verification

Run dev:test for affected wyrd-gateway Chat, routing and stream cases
and the Python OpenAI lane below. Reuse unchanged relay proof. TASK-010 owns
exact-model native Messages. TASK-002 adds discovery selection to this same journey.

## Shared delivery rules

Apply to every charter in this directory. Follow [revision 1](../spec.md)
and its [phase order](../design/notes.md#delivery-plan). Land the packet
with the first slice or earlier. Merge and verify prerequisites before
dependent rollout. Deliver by direct task dependencies. Start TASK-001
and TASK-010 independently. TASK-002 follows TASK-001. TASK-003, TASK-007,
TASK-008 and TASK-009 independently follow TASK-002. TASK-004 follows
TASK-003. TASK-005 and TASK-006 independently follow TASK-004. TASK-011 and
TASK-012 independently follow TASK-010. Start each eligible task as soon as
its prerequisites have merged and been verified on main. Metadata lists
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
