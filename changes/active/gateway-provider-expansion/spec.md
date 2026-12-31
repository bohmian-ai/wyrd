---
id: SPEC-gateway-provider-expansion
revision: 1
status: approved
---

# Gateway provider expansion

An application can discover a permitted model that supports its whole turn,
stream a function call, execute it locally and return its result through the
same client. Administrators can offer DeepSeek, Grok, Mistral and Meta Muse
with tenant credentials. Developers can use Claude Code, Codex CLI and
Antigravity CLI through the same governed gateway.

This is [gateway access, P0 change 2](../../initiatives/gateway-access/roadmap.md).
The [approved design](design/notes.md), [route matrix](design/qualification.md#routes)
and [coding client design](design/coding-clients.md) define the scope.
[Baseline results](design/early-qualification.md) and [temporary experiments](design/experiments.md)
establish gaps and feasibility. Acceptance requires the integrated implementation.

## Caller contract

### REQ-001 — Complete a streamed tool turn

With invoke permission and an eligible deployment, a stock OpenAI Python
client selects an authorized address from the native list and sends Chat
with a function, explicit output bound, streaming and usage requested.
Start with Anthropic Messages. Deliver indexed name and argument deltas,
a valid tool finish and terminal usage. On the next request the application
returns the assistant call and its local result. The supplier receives the
original call identity and result and the client gets the final answer.
The gateway never executes the tool.

Preserve text before tools, choice, order, names, IDs and argument boundaries.
Qualify forced choice, multiple calls and parallelism separately. Interleave
two calls and return results in reverse order. Inspect client events and both
upstream bodies to detect shifted indices or crossed results. A complete
Google argument may arrive in one delta. Reject malformed or mismatched
history before dispatch. Duplicate IDs, broken fragments, truncated JSON,
refusal, length limits and missing terminal events cannot produce a successful
tool finish. Preserve native refusal and incomplete outcomes.

### REQ-002 — Discover and enforce the same combinations

Expose `GET /v1/gateway/capabilities` through the standard authenticated
HTTP API with a scoped access token. Reject raw keys here. Preserve
[existing key exchange](../../completed/2026/gateway-api-key-auth.md),
native model list formats and `<deployment>/<model>` addressing. Apply
the same audited [invoke permission](../../../architecture/wyrd-security-posture.md#permission-model)
as the [native list](../../../crates/wyrd/wyrd-server-gateway/src/routes/models.rs).
Document the typed response, query options and errors in OpenAPI and the
gateway guide. HTTP serves agent discovery without new SDK, MCP, UI or CLI
discovery surfaces.

- Return `items` and optional `next_cursor` ordered by deployment then model.
  Default to 50 items, maximum 100. Resume after the last visible key and
  reauthorize each page. Edits can change later pages. Reject malformed
  cursors and filters. An exact qualified `model` lookup gives the same
  empty page for hidden and missing entries. Expose no denied names, hidden
  totals, upstream locations, secret references, balances or private terms.
- Enumerate only explicitly configured or provisioned models. An open
  restriction supplies no inventory. Exact lookup may describe an authorized
  native address with unknown features without asserting supplier existence.
- Give address, supplier, known revision, payer, applicable rate components,
  units, currency and revision. Distinguish estimates, actual customer rates
  and unknown prices. For each dialect and operation report modalities,
  context and output limits in tokens, cache controls and verified combinations
  of streaming, tool choice, parallelism, structured output and reasoning.
  Distinguish known refusals from unlisted, unknown combinations.
- Extend the [deployment contract](../../../crates/wyrd-spec/src/gateway/deployment.rs)
  with reviewed, release-versioned supplier and model facts including revision
  where known. Intersect those facts with protocol support, deployment limits
  and current grants. Recheck the actual body for every candidate, including
  overrides. Independent flags, family names and prices cannot prove a
  combination. Unknown support cannot enable new translation. Preserve
  valid native passthrough. Discovery reserves neither price nor capacity.

Select the advertised Anthropic streamed function combination from a real
page and complete REQ-001 with that exact address and options. Then page
through different authorized subsets, revoke a listed grant and offer
a healthy fallback missing one requested feature. Observe all destinations.
Excluded models receive no request, and absence of an eligible route yields
an explicit refusal.

### REQ-003 — Bound discovery cost

From authenticated page request to response, one HTTP request per page,
zero supplier or Bifrost reads and, with warm authority and snapshot and
connected listener, zero PostgreSQL statements and zero remote read waves.
Initial key exchange is separate. Reuse one coalesced read-through per
missing or invalidated resource under existing authority and snapshot
budgets. No per-row IO, supplier probe or secret resolution. Use
StatementCapture at 1 and 50 targets including denied candidates.
For concurrent requests on a cold cache and after invalidation,
observe one shared load per missing resource and no increase in statements
or sequential read waves with page size. Verify
affected cold reads with EXPLAIN on large seeded data for indexed access
without sort or full scan.

### REQ-004 — Configure built-ins without claiming custom credentials

An authorized administrator can use installed `wyrd gateway deployment put`
with deployment name, adapter, exact models, credential name and local
environment variable name instead of a file. Use the existing atomic
credential and deployment apply operation. Derive endpoint, authentication
and reference pricing. No secret in argv or readback, hand-authored document,
price import or automatic grant. Missing input or rejected configuration
leaves prior state intact. Preserve file mode and existing administration
surfaces. Verify installed CLI setup and refusal and extend affected
administration journeys for typed write and redacted readback.

Accept exactly the four additional credential identities below at the
gateway credential boundary. Preserve general token grammar. Each built-in
requires its matching identity and fixed HTTPS bearer destination. Reject
alternate auth, URL overrides and cross-binding in either direction.
After reload, rotation and revocation, verify a custom `deepseek` and a
built-in side by side. Inspect destination, model and credential isolation.
A name collision cannot change access, prices, pins or payer.

### REQ-005 — Qualify the exact supplier routes

| Adapter and model | Credential and catalog | Required upstream behavior |
|---|---|---|
| `deepseek` · `deepseek-flash` | `builtin:deepseek` · `deepseek` | `api.deepseek.com/chat/completions` and `/responses`. Preserve function history and cached input. Responses omits upstream store for absent or false, refuses true and stored continuations. Distinguish completion and failure. |
| `grok` · `grok-4.7` | `builtin:grok` · `x-ai` | `api.grok.com/v1/responses` only. Require and send explicit `store=false`. Refuse stored state and paid server tools. |
| `mistral` · `mistral-large-4-0` | `builtin:mistral` · `mistral` | `api.mistral.ai/v1/chat/completions`. Preserve streamed tools and returned IDs. Verify the `mistral-large-4` record matches the exact model ID. A similar ID outside its match rule cannot inherit that price. |
| `meta` · `muse-spark-1.3` | `builtin:meta` · `meta` | `api.meta.ai/v1/chat/completions`. Reject unsupported stop. No Responses claim. |

For every generative route in the matrix exercise bounded text, buffered
and streamed replies, native errors and terminal usage. Observe the exact
upstream path, unqualified model and supplier credential. Refuse unsupported
operations before dispatch. Retain native Chat and Responses on `gpt-5.4`,
Messages on `claude-sonnet-4-6` and GenerateContent on both Google channels.
Preserve `jev-1.16.0` SystemOne and constrained Chat keyed answers without
adding streaming. Deployment prefixes are examples. Model IDs are required.

### REQ-006 — Preserve signed Google history

Repeat REQ-001 with `gemini-3.5-flash` independently on Gemini with its API
key and Vertex with issued bearer, project and location. Verify native
generation as well. Carry `extra_content.google.thought_signature` only
on the corresponding call and restore it unchanged to the original part.
Keep supplier IDs or assign a unique turn-local ID when absent. Resolve
results from caller history. Never fabricate, log or cache signatures.

Replay the actual SDK-assembled assistant message including indices,
nullable annotations and nullable parsed arguments. Validate indices
against call order. Verify the original signed first call and unsigned
parallel peer at the receiver after reverse-order results. Stripping the
signature or testing SDK serialization alone cannot satisfy this requirement.

### REQ-007 — Preserve requested semantics

Qualify JSON mode, schema-constrained output and strict function parameters
independently. Support translated Anthropic closed objects with required
scalar properties and string enums. Preserve existing stronger support.
Use native OpenAI to verify strict functions, images and reasoning effort.
Preserve supported media and equivalent controls. Reject unrepresentable
constraints before sending content. Verify valid output, unsupported
keywords, refusal and truncation. No prompt emulation, new URL fetching,
effort guesses or disclosure of private reasoning.

Translate stateless Responses to Anthropic Messages for explicit
`store=false`, bounded output, instructions, ordered text history, functions,
calls and results. Verify caller replay, ordered output items, item and call
IDs, streamed argument deltas, terminal success or error and usage. Reject
implicit storage, previous-response references, background work, hosted
tools and unsupported items on this translation. Preserve native state pins.

### REQ-008 — Complete real coding sessions

Use the [pinned configurations](design/qualification.md#client-acceptance).
Each unmodified CLI uses only Wyrd credentials and qualified addresses.

- Claude Code 2.1.354 uses Messages. Accept the literal `beta=true` query
  on that POST only. Preserve the query-free path. Refuse duplicate,
  unexpected and credential parameters. Validate version and supported
  beta/body pairs and reconstruct only approved headers for Anthropic.
  Make the receiver reject missing required pairs. Preserve cache markers.
- Codex CLI 0.180.0 uses HTTP Responses with `web_search = "disabled"`.
  Preserve typed namespaces, nested function schemas and call identity.
  Check actual namespace declarations and separately prove namespaced
  result association before claiming execution support. Never strip tools
  or implicitly enable hosted search.
- Antigravity CLI 1.6.7 uses native Gemini with the [tested custom selector](design/early-qualification.md#antigravity-cli-167).
  Verify the actual qualified path and signed function replay.

For each, observe a local read of an unpredictable file value, matching
upstream result, client-triggered summary through the ordinary inference
route, continuation carrying that summary, actual destination file edit
and final answer. Account for every helper and summary call. Cancel another
active stream and verify upstream closure. Capture all destinations and
refuse direct supplier inference. Exit codes alone prove neither success
nor cancellation. Publish tested settings and limitations.

## Invariants and release

### REQ-009 — Preserve governance and evidence

Keep [egress controls](../../../architecture/wyrd-security-posture.md#outbound-credentials-and-ssrf-defense),
[quota](../../../architecture/wyrd-design.md#gateway-quota-enforcement),
[pricing](../../../architecture/wyrd-design.md#gateway-pricing-and-status)
and [asynchronous recording](../../../architecture/wyrd-design.md#recording-and-eventual-consistency).
BYOK works at zero Wyrd credit without inference debit. Preserve tenant
overrides, pinned enforcement and refreshed analytics. Count verified
input, output, cache reads and writes, reasoning and other chargeable units
once, including subsets. Missing, malformed, contradictory or overflowing
usage stays unknown. Verify both unknown-cost policy outcomes.

Exercise revocation, pre-output throttle, interruption after a tool fragment
and disconnect. Preserve ordered fallback, pins, cooldowns, deadlines and
safe retries. No payer switch, replay of visible output or ambiguous side
effect. Check every attempt, scrubbed bounded failures, exactly one terminal
settlement per billable call and eventual attributed `bifrost.gateway.calls`
evidence. Verify accounting effects independently of row counts.

### REQ-010 — Preserve integrated architecture and safe activation

Retain the [completed gateway structure](../../completed/2026/gateway-architecture.md#gateway-source-layout).
Inspect compiled bindings in `providers/`, shared conversions in `protocols/`
and bounded relay and dispatch in `adapter/`. Keep Skald wire and transport
ownership, concrete exhaustive dispatch including fixtures, prepared
snapshots, borrowed checks and attempt-scoped credentials. No dynamic
dispatch in selection, routing or execution, new crates, registries or
supplier branches in shared execution. Keep gateway Rust files within
2,500 physical lines. No new blocking waits, per-call database writes,
request-time price fetches or client rebuilds.

Follow the [dependency-based delivery plan](design/notes.md#delivery-plan). Between
merges retain existing calls and refusals outside delivered combinations.
Ship each capability with its converter. Deploy all readers before new
writes and hold activation during mixed versions. Rollback stops selection,
drains attempts and removes new configuration before reverting readers.

Use real clients, WyrdTestServer, repository Postgres and controlled receivers
under [repository testing policy](../../../TESTING.md). Missing prerequisites
fail explicitly. Verify generated contracts. Require [dated live evidence](design/qualification.md#publication-rule)
before advertising exact compatibility and supplier permission before
external activation, including written Meta authorization even for BYOK.
Keep failed required rows open.

## Outside this change

No migrations, aliases, bare IDs, Prompt semantic changes, new hosted state,
Python constructors, managed provisioning, payments or commercial launch.
[Managed billing](../managed-inference-billing/design/notes.md) owns paid
access. The [initiative](../../initiatives/gateway-access/design.md#initiative-completion)
retains all P1 work, including general counting, remote compaction, cache
controls and load balancing. A newly required operation or authority change
returns to design. The [older draft](../../backlog/gateway-jev-deepseek-providers/spec.md)
is superseded by this revision.
