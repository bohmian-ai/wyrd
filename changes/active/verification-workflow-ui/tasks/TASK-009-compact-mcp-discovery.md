---
id: TASK-009
kind: implementation
status: proposed
spec: SPEC-verification-workflow-ui
spec_revision: 12
requirements: [REQ-030, REQ-031, REQ-032, AC-023, AC-024, AC-025]
depends_on: [TASK-008]
---

# Compact MCP discovery and journey-selected public surfaces

## Outcome and contract

An agent connects to Wyrd, sees ten read tools (eleven with eligible writes),
and discovers/inspects/invokes less-common operations, including administration,
on demand. Preserve the existing operation contracts and authorization while
ending the rule that an HTTP addition automatically needs CLI, MCP and SDK
additions. Implement approved [spec revision 12](../spec.md#compact-mcp-discovery-and-surface-ownership).

The [finalized design](../design/task-009-mcp-notes.md) and
[connected proposal](../design/task-009-mcp-discovery.md) define the chosen
direct catalog, facade inputs/outputs, flow, limits and authority updates.
[Research](../design/task-009-mcp-research.md) supports progressive discovery;
it is not evidence of measured Wyrd token/latency improvements.

TASK-008 supplies completed-details inspection, feedback reads/writes and their
existing server/client operations. Consume its integrated catalog, not an older
snapshot that omits these capabilities. Its predecessors supply PR admission,
retained reads and the other existing verification paths. No new prerequisite
task is required for the current gateway/principal/connection operations.

## Existing owner and implementation flow

`crates/wyrd/wyrd-server/src/mcp/mod.rs::WyrdMcpHandler` owns the descriptor
catalog, request-derived caller, advertised list and dispatch. Extend that
complete flow and reuse its domain adapters in `mcp/{bifrost,cards,verification,
principals,gateway,operators,github,guide}.rs`. `wyrd-mcp` owns client transport,
not the server. Public facade contracts belong in `wyrd-spec`; domain services
keep durable behavior and authorization. The installed `jsonschema` dependency
can validate selected operation arguments without a new dependency or runtime.

The connected flow is authenticated request → compact tools/list → bounded
operation search/browse → one exact schema/effect/scope inspection → read or
write invocation with operation ID and argument object → the existing typed
domain adapter/service → its existing structured result or stable error.
Known identifiers may skip discovery; inspection grants no permission.

One authoritative operation catalog must supply direct descriptors, searchable
records and dispatch metadata so schemas, effect and permissions cannot drift.
The seven retained direct tools are `wyrd.guide`, `cards.list`, `cards.get`,
`bifrost.list_tables`, `bifrost.describe_table`, `bifrost.query`, and
`verification.get_execution`. Add `wyrd.search_operations`,
`wyrd.describe_operation`, `wyrd.read`, and conditionally `wyrd.write` as agreed.
The complete existing operation inventory remains available, with non-direct
names accepted as operation IDs rather than tools. New operations default to
on-demand discovery. Do not hide all schemas inside an enum or union in a facade.

Reuse the existing coarse write exposure rules for discovery and preserve
operation-specific scope and exact-resource authorization at execution. There
is no new generic write permission. Read dispatch cannot mutate, and facade
operations/probes cannot be recursively dispatched. Keep tenant/principal and
delegation identity in verified context; preserve audit boundaries, cancellation,
shutdown tracking, tracing, query limits, idempotency keys and feedback revisions.
Do not add new IO waits for catalog discovery or schema compilation per call.
Private catalog representation, Rust module layout and validator storage remain
implementation-owned.

## Documentation and affected consumers

Apply the agreed authority corrections before the corresponding runtime change:

- `AGENTS.md`: replace blanket projection-in-each-SDK language with surface
  coverage chosen by the user/agent journey. Keep first-class client languages,
  shared server behavior and tests on surfaces actually shipped.
- `agent_docs/agent-surfaces.md` and the owning MCP/public-client sections of
  `architecture/wyrd-design.md`: distinguish directly advertised tools from
  on-demand operations; preserve read availability, scope checks and the
  accepted coarse client approval limitation of `wyrd.write`.
- `changes/spec-driven-development.md` and applicable repository workflow
  skills: prevent planning/review from inferring extra surfaces from an HTTP
  change. Keep every explicitly approved capability promise and real journey
  proof for delivered surfaces. Fix actual contradictory wording at its owner;
  do not add a parallel checklist or rewrite unrelated workflow rules.

Update the MCP reference, authorization guidance, affected verification
walkthroughs and `wyrd.guide`/setup examples. Inventory first-party named calls,
including MCP journeys, CLI proxy journeys and any Skald registrations, and
route them through the actual advertised surface. Generic MCP clients retain
ordinary tools/list and tools/call; no provider-specific loading facility is
required. No SDK domain methods, CLI domain commands or HTTP operations are
added merely to mirror this MCP projection.

Nothing has shipped. Replace names and callers together with no compatibility
aliases, parallel endpoint, activation toggle or release migration. No database
migration, execution runtime, live model A/B comparison, performance threshold
or new evaluation platform is in scope. Do not reopen prior UI tasks or turn
bounded feedback/history reads into eager status payloads.

## Acceptance scenarios and implementation evidence

Keep this list as the evidence record. Add actual assertion locations, focused
commands/results and limitations in place; new test names/selectors are chosen
and recorded during implementation. Existing journeys supply unchanged domain
coverage rather than requiring every scenario to be recreated.

1. **Compact first contact — REQ-030 / AC-023.** Start a real WyrdTestServer
   and connect an authenticated `rmcp` client with read-only credentials, then
   credentials eligible for existing mutations. Assert the exact ten/eleven
   production descriptors and deterministic order; no write facade for the
   reader, no fixture probe in ordinary startup, and valid object-root schemas
   without full-catalog enums/unions. Search/inspection does not change tools/list.
   Tier 1 owner: `wyrd-mcp/tests/bifrost/mcp/discovery.rs` through `/mcp`.

2. **Discover and use retained evidence — REQ-030–031 / AC-023–024.** Seed
   actual retained verification data with the existing fixtures. Search/browse
   the eligible operation inventory, continue pages and inspect selected details,
   history/publication and feedback schemas. Invoke through `wyrd.read` using IDs
   and arguments supplied by those real results; retain precise producer/finding
   identity, bounded paging and the existing structured response. Verify all
   eligible existing operation IDs remain discoverable, unavailable writes stay
   hidden and known reads work without a prior inspection. Invalid cursor,
   unknown operation and invalid nested arguments fail clearly. Tier 1 owners:
   MCP discovery and verification modules; pure ranking/schema negatives may
   additionally use owner-local unit tests.

3. **Administration on demand and scoped refusal — REQ-031 / AC-024.** With
   real scoped credentials and existing gateway/principal fixtures, discover,
   inspect, read, change and read back administrative state through the facade.
   Preserve existing receipts and audit outcomes. Exercise the existing mutation
   exposure groups in their owning MCP journeys; specifically refuse gateway
   administration with only feedback-write authority, an out-of-scope Verifier,
   foreign-tenant targets, writes via `wyrd.read`, reads via `wyrd.write`, recursive
   facade/probe invocation and arbitrary identifiers. Refusals disclose no foreign
   state and create no unauthorized changes. Tier 1 owners: MCP gateway,
   principals, operators, GitHub and verification journey modules with real
   Postgres/server dependencies.

4. **Preserve domain and request lifecycle — REQ-031 / AC-024.** Route the
   existing verification/PR admission and feedback journeys through discovered
   operation IDs. Keep their actual retry/idempotency, stale-changing feedback,
   delayed visibility and permission assertions. Follow accepted work through
   the retained direct execution-status tool. Route affected Bifrost and
   verification cancellation/shutdown cases through dispatch, preserving request
   context, settlement and stable errors. Reuse existing domain proof and add
   only missing adapter-path assertions; no new durability guarantee or failure
   harness. Tier 1 owners: existing MCP verification/GitHub/query/connectivity
   journey modules.

5. **Consumable instructions and journey-based policy — REQ-032 / AC-025.**
   Run the setup/guide and affected first-party proxy journeys against the real
   server. Their examples identify advertised tools or facade envelopes with
   exact operation schemas; removed direct names are no longer taught as tools.
   Check source/docs for affected named callers. Static document proof establishes
   that authority and applicable spec/plan/review instructions choose surfaces
   by journey, retain tests on shipped surfaces, and introduce no parity mandate,
   compatibility mechanism or model-evaluation requirement. Preserve earlier
   explicit capability contracts. Tier 1 owners: MCP discovery and existing CLI
   MCP proxy journeys; documentation proof is source/link/command validation.

## Focused verification

Use `mise run test:bifrost:journey:mcp` as the existing environment-owning MCP
runner. Record focused selections for affected existing tests and any new tests
using the repository-managed Postgres setup and TESTING.md's named-test rules;
no invented selectors or tests are prescribed by this task. For changed CLI
proxy callers, use the relevant selection under `mise run test:cli:journey`.
Do not repeat full language/UI lanes for unchanged domain behavior.

Run `mise run fmt`, `mise run lints`, `mise run codegen:check`,
`mise run check:deps`, `mise run check:tenant-isolation` and the owning
`mise run docs:check` for touched contracts/docs, without widening to `gate`.
Inspect existing `mise.toml` tasks before choosing narrower selections.
Report behavioral evidence without claiming agent-speed or token savings.
