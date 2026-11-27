# Compact MCP discovery with complete operation access

Status: finalized — maintainer aligned with this design and requested TASK-009 in verification-workflow-ui. Implementation remains a separate step.

## Outcome and scope

An agent connects to Wyrd, sees a small investigation surface, and can discover
and invoke any existing MCP operation without loading every operation's schema
up front. Administration remains available on demand, as the maintainer chose.

Propose **ten read tools and one conditionally advertised write tool**, down
from the current source fixture's 30 reads and 65 all-scopes tools. Preserve all
65 existing operation contracts and their server behavior. This is an exact
proposed catalog, not an industry-recommended maximum or a measured token saving.

The scope is the MCP projection and its documentation, consumers and tests.
HTTP routes, SDK domain methods, CLI domain commands, verification semantics,
permissions, persistence, and audit ownership do not change. No database
migration, new execution runtime, vector index, provider API, feature flag,
session state, toolset activation, or arbitrary HTTP dispatch is needed.

## What an agent sees on connection

Keep these seven existing tools directly advertised and callable:

| Tool | Why retain it directly |
|---|---|
| `wyrd.guide` | First-contact instructions and workflow guidance |
| `cards.list` | Find the exact components being investigated |
| `cards.get` | Read a component and discover its binding identifiers |
| `bifrost.list_tables` | Discover the caller's available evidence tables |
| `bifrost.describe_table` | Obtain the schema needed for a bounded query |
| `bifrost.query` | Investigate retained evidence through the existing bounded read path |
| `verification.get_execution` | Follow admitted work and read its compact status/result |

These are a proposed default chosen from current investigation journeys, not
usage telemetry. Detailed execution inspection remains on demand because its
large contract is unnecessary for polling and first contact. The maintainer has accepted this shortlist as part of the complete design.

Add these four facade tools:

| Tool | Contract |
|---|---|
| `wyrd.search_operations` | Search or browse concise operation records; no full schemas |
| `wyrd.describe_operation` | Return one exact operation's input/output schemas, description, effect and invocation route |
| `wyrd.read` | Invoke one existing read operation by identifier with its typed argument object |
| `wyrd.write` | Invoke one existing mutation operation, preserving its own scope and authorization |

`wyrd.write` is advertised only when the caller qualifies for at least one
existing MCP mutation. The other ten tools remain advertised to authenticated
callers, preserving read availability. Visibility never promises access to a
particular resource: the selected operation still authorizes its exact target.

The four facade schemas contain no enum of all operation identifiers and no
union of all operation bodies/results. Otherwise the definitions would merely
move into another large schema. Their root inputs remain closed JSON objects,
compatible with the existing MCP schema-shape contract.

The production maximum is eleven descriptors for this proposal. The explicit
test-support context probe retains its existing fixture-only exposure and is
not counted as a product tool. New domain operations enter the on-demand
catalog by default; adding a direct tool requires a justified user journey and
an intentional update to the approved direct catalog.

## Discovery contracts

Suggested public fields below are part of the proposed wire design. Private
Rust type names and file decomposition remain implementation-owned.

### Search and browse

Input:

```json
{
  "query": "gateway fallback policy",
  "namespace": "gateway",
  "effect": "write",
  "limit": 5
}
```

All fields are optional; an omitted/empty query browses the selected catalog.
`namespace` is an exact namespace filter; `effect` is `read` or `write`.
Limit defaults to 5, at most 20. Query length is bounded to 256 Unicode scalar
values. A returned `next_cursor` continues the same query/filter selection;
invalid or mismatched cursors are rejected rather than silently restarting.
Reuse the repository's applicable cursor conventions; no stored search session
is required. A catalog change invalidates affected continuation cursors with
an actionable restart response, not a partially mixed listing.

Each result contains only `operation`, a short `summary`, `namespace`, `effect`,
and `invoke_with` (the retained direct tool, `wyrd.read`, or `wyrd.write`).
The response also carries `next_cursor` when more matches exist. No schemas,
tenant resource inventory, configuration values, credentials, or sample tenant
data appear in search results.

Use deterministic lexical search over operation identifiers, concise summaries
and a small authored keyword list where ordinary task words differ from names.
Exact identifier matches rank first, then phrase/token matches, then identifier
order as the tie-breaker. Browsing sorts by identifier. Search quality can be
improved without an LLM, embeddings, or external service. For this catalog size,
a bounded in-memory scan is sufficient; no search infrastructure is justified.

Search covers all current read operations, and only mutations exposed by the
caller's existing coarse scope rules. These are the same rules currently used
to append write descriptors. Search does not change `tools/list`.

### Inspect one operation

Input:

```json
{"operation":"gateway.put_fallback_policy"}
```

Return its exact existing name as `operation`, title, complete description,
`input_schema`, available `output_schema`, original annotations, `effect`,
and `invoke_with`. Return coarse MCP write-scope alternatives as structured
permission values: OR between alternatives, AND within an alternative. An empty
list means no additional MCP write scope; it never means no domain authorization.
Resource-scoped authorization remains explicitly `evaluated_on_call`, because
search has no target resource to authorize.

Derive schemas from the same contracts used by dispatch and existing direct
descriptors. Do not copy schemas into a second hand-maintained catalog. Reuse
existing coarse exposure rules as the source of the scope metadata, including
principal credential revocation's alternative permissions and resource-scoped
Verifier grants. Descriptions continue to explain domain prerequisites.

Unknown identifiers and writes outside the caller-visible operation catalog
return the same MCP invalid-parameter error with structured
`reason: operation_unavailable` data. This response points back to search and
does not disclose resource existence. A familiar caller may
invoke a known identifier without first inspecting it: inspection is discovery,
not a capability token or a server-maintained prerequisite.

## Invocation contracts

Both dispatch tools accept this closed envelope:

```json
{
  "operation": "gateway.put_fallback_policy",
  "arguments": {}
}
```

The empty `arguments` object above is only the envelope shape. A real invocation
must supply the exact body returned by `describe_operation`; the dispatcher
does not invent a replacement gateway policy contract.

`operation` identifies one registered existing MCP operation. `arguments` is
required and must be an object, including `{}` for argument-free operations.
It cannot override the caller, tenant, transport metadata, permission grants,
or request context. The facade's identifier length is bounded to the registered
identifier vocabulary's supported bound; request-body/depth limits reuse the
existing MCP/HTTP admission limits rather than introduce a larger payload path.

Execution proceeds as follows:

1. The existing `/mcp` middleware verifies credentials, tenant and request
   correlation and produces the trusted request context.
2. The facade parses its envelope and resolves the operation in the server's
   single operation catalog. Facade operations themselves and the fixture probe
   are excluded from that catalog, preventing recursive dispatch.
3. `wyrd.read` rejects any mutation identifier; `wyrd.write` rejects any read
   identifier. There is no automatic rerouting and no permission escalation.
4. Validate the nested argument object using the selected operation's existing
   schema, then pass it to the same typed argument decoder and adapter used by
   the retained direct path. Reuse the installed `jsonschema` dependency; compile
   validators once per process/catalog, never once per invocation. Disable
   external schema retrieval; generated local schema references resolve locally.
5. The owning operation performs its existing authoritative authorization,
   audit, validation and behavior. Preserve any distinct existing MCP write
   admission as well as domain authorization; sharing exposure metadata must
   not replace exact-resource authorization or add redundant audited checks.
6. Return the existing `CallToolResult` payload unchanged. Domain failures remain
   structured tool errors with stable Wyrd codes; malformed facade input and
   unknown identifiers use the existing MCP invalid-parameter convention.

The generic tools' output schema describes a structured object rather than a
union of every domain output. `describe_operation` supplies the exact selected
output schema for interpretation and validation. Retained direct tools keep
their existing precise input/output schemas. No extra wrapper duplicates a
potentially large evidence result.

Schema-validation failures identify the safe argument path and expected shape,
without echoing supplied secrets or raw configuration. Existing operation
decoders and domain validation remain authoritative for semantic constraints.
The implementation must reconcile schema/decoder discrepancies at their owner
rather than accept different contracts for direct and dispatched calls.

One invocation performs one operation. There is no batching, transaction across
tools, automatic retry, implicit polling, arbitrary URL, code string, or generic
SQL expansion. Existing idempotency keys, feedback revisions, query bounds,
deadlines, cancellation and eventual-consistency behavior carry through intact.

## Agent journeys

### Investigate a failed verification

The agent finds a component through `cards.list`/`cards.get`, reads a known
execution through `verification.get_execution`, then searches for execution
details or invocation history. It inspects the selected operation's schema and
calls `wyrd.read` using the exact execution ID. It receives the same retained
details, publication selectors or paged history as today. It can query retained
evidence directly through the Bifrost tools. Feedback remains a separate paged
read; large reports and all authors' feedback are not appended to every status
response.

### Change an administrative policy

The agent searches for `gateway fallback policy`, inspects
`gateway.get_fallback_policy` and `gateway.put_fallback_policy`, and reads the
current policy through `wyrd.read`. With the existing gateway write scope, it
submits the exact policy request through `wyrd.write`. Existing gateway
administration authorizes the caller, persists the change and audits at its
existing boundary. The agent reads it back. Another caller without that scope
cannot obtain write access by guessing the operation identifier.

### Submit work or save finding feedback

Search and inspect `verification.enqueue`,
`github_connection.review_pull_request`, or
`verification.save_finding_feedback` as appropriate. Invoke through
`wyrd.write` with the existing idempotency key or expected revision. Follow an
accepted execution using the directly available `verification.get_execution`.
Existing same-request retries, stale-changing feedback conflicts, delayed
read visibility, cancelled executions and source/provider failures retain their
current meanings. Discovery and inspection do not start work or change verdicts.

## Authorization, annotations and client approval

There is **no new `mcp:write` permission**. Seeing `wyrd.write` means only that
at least one existing mutation is exposed. A caller holding only
`executions:write` must still be refused for gateway administration. A scoped
Verifier grant must still be refused for another Verifier. A tenant admin must
still satisfy existing last-admin and other domain invariants.

The write facade advertises conservative annotations: read-only false,
destructive true, idempotent false, and open-world true, because its permitted
operations include destructive and external effects. These annotations describe
the aggregate tool, not the idempotency of every operation. Read dispatch is
read-only and cannot reach a write adapter. Operation inspection preserves
the precise original hints for clients that can use them.

The approval panel in a generic client can show the outer tool name, operation
identifier and nested arguments. It will not automatically obtain an individual
operation's native tool title or approval policy. Consequently, a client's
blanket auto-approval of `wyrd.write` covers every mutation allowed by that
credential. Wyrd scopes remain the server-side limit. The design does not
pretend inspected metadata restores native per-operation host approval rules.

**The maintainer accepted this limitation when aligning with the complete design.**
If per-operation client allowlists are a supported requirement, this facade
cannot fully preserve them. The meaningful alternative is a compact direct
read surface plus separately advertised typed write tools and host-side
deferred loading, accepting a larger scoped catalog. No bespoke approval-token
or confirmation service is proposed to obscure that choice.

## Existing owners and implementation flow

The server owner is
[`WyrdMcpHandler`](../../../../crates/wyrd/wyrd-server/src/mcp/mod.rs).
Its current `catalog`, `list_tools` and `dispatch` already connect operation
descriptors, request context and domain adapters. Extend that owner rather than
add another service or call back into HTTP.

Suggested private structure: one process-owned immutable operation catalog with
the current descriptor, read/write classification, coarse exposure metadata,
and prepared validator. The existing handler owns request-specific visibility
and dispatch. The direct allowlist and discovery facade are two projections of
this same catalog. The current operation match/adapters remain the execution
owner; extract a common internal invocation path without recursive MCP calls.
Retained direct calls and dispatched calls use the same selected schema and
decoder, with request context, trace span, tracker and cancellation preserved.

This small catalog is justified by keeping discovery and invocation aligned,
and by avoiding repeated schema generation/compilation. It is not a generic
plugin framework: no extensibility trait, dynamic registration protocol or
second source of operation behavior is needed. Precise Rust storage and lookup
choices are implementation-owned.

New facade request/response contracts belong in `wyrd-spec`, with no dependency
on `rmcp` or runtime IO. The runtime adapter projects MCP descriptors into those
plain contracts. Existing domain contract ownership stays in place. A broad
migration of every existing adapter DTO is outside scope; any shape reused in
discovery comes from its existing schema owner.

Update the server instructions and setup/guide examples so they teach the
direct surface and on-demand path without listing every operation/schema in
the initial instructions. Update
[`mcp-tools.md`](../../../../docs/src/content/docs/reference/mcp-tools.md),
agent authorization guidance and affected verification walkthroughs. The
client-only `wyrd-mcp` transport keeps its protocol responsibilities; it needs
no custom loading or provider-specific extension. Existing generic MCP clients
call the new facade with ordinary `tools/call` requests.

Inventory source consumers before implementation: named MCP calls in journeys,
CLI proxy tests, guide examples, documentation and any Skald tool registrations.
Generic consumers learn the new descriptors normally; hard-coded consumers of
removed direct names must change. This source pass located named callers in
the MCP and CLI journeys and docs; a complete internal-consumer audit remains
implementation work, not claimed completed research.

## Public transition and authority changes

The 58 operations outside the direct shortlist retain their identifiers as
on-demand operation IDs, but cease to be MCP tools. For example,
`verification.get_execution_details` remains an operation accepted by
`wyrd.read`; calling it directly as a removed tool returns unknown tool.
This distinction is deliberate, not a compatibility alias.

Nothing has shipped, as confirmed by the maintainer. Replace the projection
directly and update first-party callers and instructions together. No release
migration or compatibility planning is required.
Do not retain a second legacy endpoint, advertise duplicate tools, or introduce
an activation toggle. Existing protocol revision, JWT edge, private cache
metadata and stateless transport remain unchanged.

The maintainer has agreed to the direction and requires documentation updates:

- Keep `AGENTS.md`'s always-available reads and scoped writes. Clarify in the
  narrow agent-surface authority that availability covers read operations
  discovered through the facade; every read need not be a separate tool.
- Keep stable identifiers, schema derivation, tenant identity from the server,
  bounded work, and domain authorization in
  [`agent-surfaces.md`](../../../../agent_docs/agent-surfaces.md). Add the
  distinction between directly advertised tools and on-demand operations, and
  document the generic-write approval limitation.
- Update the owning verification MCP projection in
  [`wyrd-design.md`](../../../../architecture/wyrd-design.md) so currently named
  execution/evidence projections remain available as operations through the
  compact surface. Preserve their behavior and all security requirements.
- Preserve the approved verification-workflow-ui outcomes, including retained
  execution inspection, PR admission and feedback on MCP. TASK-009
  updates how those operations are discovered/called after TASK-008, without
  silently rewriting its domain contracts or earlier task acceptance.
- Revise `AGENTS.md`'s blanket instruction to put a projection in each SDK.
  Surface coverage follows an identified user/agent journey, not HTTP endpoint
  parity. HTTP additions do not automatically require SDK methods, CLI commands,
  or MCP tools. All languages remain first-class through supported, consistent
  contracts; they need not mirror every transport operation as a convenience
  method. Explicit existing capability promises remain in force until revised.
- Keep journey tests on every surface a capability actually ships. This testing
  rule is not a requirement to ship every capability on every surface. Update
  the workflow guidance to require a brief chosen-surface rationale and prevent
  planning/review from inferring additional surfaces. Do not add a new checklist
  artifact or weaken tenant isolation or behavioral proof.

These authority revisions are part of TASK-009 under approved spec revision 12.
They must be applied before the corresponding runtime behavior; design approval
does not itself edit architecture or claim a completed implementation.

## Operation coverage

The source fixture currently inventories these 65 operations:

| Namespace | Existing operations | Direct in this proposal | On demand |
|---|---:|---:|---:|
| `bifrost` | 4 | 3 | 1 |
| `cards` | 2 | 2 | 0 |
| `wyrd` | 1 | 1 | 0 |
| `verification` | 15 | 1 | 14 |
| `principals` | 16 | 0 | 16 |
| `gateway` | 18 | 0 | 18 |
| `operator_connections` | 5 | 0 | 5 |
| `github_connection` | 4 | 0 | 4 |
| Total | 65 | 7 | 58 |

All 65 operation descriptors participate in discovery, subject to the existing
write exposure rules. A direct result's `invoke_with` points to its direct tool;
read/write dispatch may also invoke a registered direct operation of the matching
effect through the same shared path. This avoids separate semantics and supports
callers that use one uniform operation client. The facade tools themselves are
not searchable domain operations.

The inventory is a snapshot, not permission to drop operations added by concurrent
verification work. Implementation must reconcile the complete integrated catalog
and preserve each shipped operation. Any additional operation remains on demand
unless a later approved design changes the direct shortlist.

## Proof and acceptance observations

Use the real MCP client → `/mcp` → `WyrdTestServer` + repository Postgres → MCP
client journey. Reuse the owning tests and runner,
`mise run test:bifrost:journey:mcp`; do not substitute a unit-only catalog test.

1. A read-only caller discovers exactly the ten proposed read descriptors and
   no mutation facade. A caller with any exposed mutation discovers eleven.
   Full schema roots remain valid objects, ordering is deterministic, and the
   search/inspect schemas do not contain all operation bodies or identifiers.
2. Browsing/searching exposes every eligible existing operation with no duplicate
   IDs. Inspect each operation's schema and compare it with its execution
   contract. Search paging, exact lookup, unknown input and unavailable writes
   have deterministic, bounded results.
3. Drive component investigation, execution details/history/publications, a
   bounded Bifrost query, queued submission, PR review and finding feedback
   through the actual proposed surface. Preserve their existing negative,
   eventual-consistency, idempotency and concurrency assertions where affected.
4. Drive a real administrative read/change/readback through search, inspect and
   dispatch. Exercise all mutation exposure groups already represented by the
   current journeys. Refuse a gateway mutation using only feedback-write scope,
   an out-of-scope Verifier, and a foreign-tenant target. Refuse writes routed
   through `wyrd.read`, facade recursion, arbitrary operation names and unknown
   nested fields. Preserve credential secrecy and existing audit outcomes.
5. Preserve request tracing, cancellation and shutdown settlement on dispatched
   Bifrost and verification work. The adapter must introduce no database/object
   store/network wait for discovery, no extra durable write, and no new retry or
   result-recording boundary.
6. Update the existing setup/guide and first-party MCP consumer journeys to use
   real discoverable names and exact nested arguments. Removed direct names fail
   clearly; docs and guide examples do not teach them as tools.

The maintainer rejected the proposed live A/B evaluation as overkill. No model
comparison, repetition matrix, performance threshold or separate evaluation
harness is part of this change. Keep the focused real-server MCP journeys above
and catalog/schema assertions. Do not claim measured token savings or faster
agent selection: those have not been established for Wyrd.

Run the owning format/lint, schema/codegen, dependency and tenant-isolation lanes
for the eventual implementation; update existing CLI/doc checks when those
consumers change. The planner must identify actual tasks and exact focused test
commands from current `mise.toml`/`TESTING.md`. No benchmark or broad aggregate
gate is added solely by this design.

## Finalized handoff

The maintainer agrees with the compact/on-demand direction, keeping
administration available, and revising blanket surface-parity rules. The
unshipped surface needs no compatibility mechanism. Do not request agreement
on these decisions again.

Live A/B evaluation is excluded at the maintainer's request. Carry the agreed
direction and focused behavioral verification into the eventual specification.
Eleven tools is the selected proposal, not evidence of an optimal count.
Generic-write host approval remains a documented limitation, not a promise
that Wyrd can restore per-operation client policy. Registry representation,
module layout and validator storage remain private implementation choices.
