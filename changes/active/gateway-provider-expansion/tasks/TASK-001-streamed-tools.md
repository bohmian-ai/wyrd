---
id: TASK-001
kind: implementation
status: ready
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
