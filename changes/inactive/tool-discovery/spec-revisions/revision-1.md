---
id: SPEC-tool-discovery
revision: 1
status: approved
---

# Progressive discovery for public MCP and Wyrd Agent tools

## Problem, outcome and approval boundary

Whole-catalog Agent authoring is useful, but the current runtime eagerly sends
all selected tool schemas to the model. As built-in and external catalogs grow,
unused definitions grow the initial request. Public MCP has the same discovery
problem across a larger operation inventory.

Use one discover → inspect → validate → invoke mechanism with boundary-specific
catalogs and execution contexts. Public clients keep the agreed compact MCP
surface; Wyrd-bound Agents get three fixed controls over their selected tools.
Users keep kind: wyrd and optional only without enumerating tools to avoid
schema overhead. Tools keep their existing behavior and exact authority.

The maintainer explicitly approved revision 1 and its scope transfer on
2026-11-26. Task execution remains subject to the prerequisites below. REQ-030–032
transfer the approved public scope from verification-workflow-ui revision 13;
REQ-033–035 record the agreed hosted extension. The original source assignment is superseded by this approved transfer;
only the TASK-009 in this packet owns implementation. No production or Git integration is performed here.

Design: [finalized scope and flow](design/notes.md), with primary research and
rejected alternatives in the linked supplements. Existing handlers and the
hosted session own execution; shared discovery avoids another runtime. Discovery
adds model turns and spends existing allowances. Generic arguments require
selected-schema validation rather than relying on provider-native strict tool
schemas. No token/latency/quality improvement is claimed without measurement.

## Public MCP contract


**REQ-030 — Compact tools, complete operation access.** An authenticated MCP
caller discovers the seven direct tools `wyrd.guide`, `cards.list`, `cards.get`,
`bifrost.list_tables`, `bifrost.describe_table`, `bifrost.query` and
`verification.get_execution`, plus `wyrd.search_operations`,
`wyrd.describe_operation` and `wyrd.read`. Advertise `wyrd.write` only when the
caller qualifies for an existing MCP mutation: ten read tools, eleven production
tools at most. Keep fixture-only probes outside the production catalog.

All existing MCP operations remain discoverable and callable, including
administration. Other operations retain their IDs as on-demand operations, not
additional advertised tools. Bounded deterministic search/browse returns concise
records and pagination; inspection returns one operation's actual schema,
effect, invocation route and scope requirements. Neither changes `tools/list`
or grants authority. The facade schemas do not enumerate every operation or
embed all domain schemas; identifiers and argument objects select an operation
whose schema is inspected on demand. Known operations may be invoked without a
previous inspection request; no conversation/session state is required.

**REQ-031 — Shared dispatch with unchanged domain boundaries.** Direct calls
and read/write dispatch use one authoritative operation catalog and the existing
typed domain adapters. A dispatch envelope identifies one registered operation
and its argument object; read dispatch refuses writes, write dispatch refuses
reads, and neither can recursively invoke facade tools, fixture probes, arbitrary
URLs or code. Validate the selected operation's arguments and preserve its
structured result/error, exact-resource authorization, existing explicit MCP
write scopes, tenant/principal identity from server context, audit boundaries,
idempotency/revisions, query limits, cancellation and shutdown behavior. Seeing
one write capability never authorizes another. No new broad permission, execution
runtime, storage migration, batching or automatic retry is added.

Generic write approval at a client covers the credential's permitted mutations;
operation inspection preserves precise metadata but cannot restore separate
native client approval policies. Preserve this accepted limitation explicitly.
Replace the unshipped direct-call surface and its first-party consumers together,
without aliases or compatibility machinery. Detailed history and publications
remain bounded operations rather than additions to every status read.

**REQ-032 — Journey-selected surfaces and focused proof.** Revise owning
architecture, contributor and workflow guidance so HTTP operations do not
implicitly require CLI commands, MCP tools or SDK convenience methods. Choose
surfaces from the actual human/agent journey, retaining first-class language
support, shared typed server contracts and explicit existing capability promises.
New MCP operations default to on-demand discovery; additional direct tools need
an intentional journey-based decision. Read availability includes always-available
read discovery/dispatch and does not require one advertised tool per operation.

Keep real-server journey proof for every surface actually shipped. Cover compact
discovery, on-demand invocation/administration and permission/tenant refusals,
using existing test owners. Do not add live model A/B comparisons, performance
thresholds or a new evaluation platform, and do not claim unmeasured token or
selection-speed improvements. The named direct catalog and its schema assertions
supply structural proof; operation journeys supply behavioral proof.


## Hosted Agent contract

**REQ-033 — Fixed exposure over selected capabilities.** When a Wyrd-bound Agent
session has selected tools, expose exactly wyrd.search_tools, wyrd.describe_tool
and wyrd.tool to the model, using existing provider-safe name projection. Keep
existing tool_sources/tool_names selection, deduplication, qualified identities,
optional only and explicit step-only publish. Selected built-ins and registered
external MCP tools use the same hosted discovery path. A session selecting no
tools gains no tool capability. Arbitrary local/custom Skald tools outside this
binding are outside this change.

Search/browse returns bounded deterministic pages of selected IDs, concise
summaries, source and effect metadata. Describe returns one selected tool's exact
description/input schema, available output schema, source/effects and
on-call authorization information. Neither executes the tool or grants authority.
The closed invocation envelope is {tool: <selected ID>, arguments: <object>}.
Known IDs may skip discovery. The controls cannot invoke themselves. Initial
control schemas and instructions do not enumerate the catalog or embed its
schemas; adding catalog entries leaves this initial exposure unchanged.

**REQ-034 — Shared mechanics, existing execution and evidence.** Public MCP and
hosted sessions reuse descriptor/schema, bounded search/paging and selected-schema
validation mechanics where their responsibilities match. Each tool has one
owning definition. Public visibility does not add capabilities to a hosted
selection. Hosted invocation resolves the exact selected BuiltinTool or pinned
Mcp Card/tool identity and uses the existing Dispatch, permission, audit,
workspace, source/destination/credential and lifecycle owners, never self-HTTP
or another login. No new generic tool permission or second execution registry.

Validate the envelope and selected nested arguments before execution; unknown,
unselected, malformed and recursive targets fail without domain side effects.
Permission checks remain against the accepted invocation authority under the
owning security contract: later grants cannot widen a run; grant revocation takes
effect at the next accepted run; external source revocation remains independent.
A display/normalized name is not authorization identity. Preserve the existing
ToolBridge restrictions, including nested code.run/fs.write/publish exclusion.

A real invocation retains one existing underlying-tool record, original
arguments, recipient and provider call_id, including publish's existing replay
anchor. Do not replace that record with the generic facade identity or record
the same operation twice. Discovery exchanges stay in existing history/journal.
Typed ToolOutput, media, original references/citations, delivered-byte/digest
accounting and returned-reference charging survive generic dispatch unchanged.

**REQ-035 — Bounded use and continuation.** Each discovery/describe request and
each invocation consumes one existing tool-call allowance; an invocation is not
charged again for its envelope. Invalid/unknown control requests are bounded
and counted. Reuse argument/result limits, deadlines, cancellation, concurrency,
stop and shutdown behavior; nested arguments cannot bypass outer request limits.
Selected-schema validators resolve no external references and are prepared at
the catalog/source binding lifetime rather than per invocation.

Continuation uses existing conversation/journal/session owners and accepted
binding rules, without a second catalog or loaded-tool store. Compaction may
remove inspected definitions; rediscovery remains possible within the selection.
Preserve pinned evidence references and do not replay completed effects. The
request's actual control definitions, discovered schemas/history and returned
media are inputs to the existing accounting owner. No new accounting or
compaction implementation is added by this task.

## Acceptance observations

- A real public MCP reader/writer sees the agreed compact catalog and can
  discover/inspect/invoke current operations while refusals and lifecycle behavior
  remain intact (REQ-030–032).
- A real Wyrd-bound Agent selecting kind: wyrd discovers and invokes internal
  and selected external tools through three controls, consumes actual content
  and retains exact evidence. Adding many catalog entries leaves initial
  definitions/instructions unchanged (REQ-033–034).
- Negative, budget, cancellation, publication and continuation cases establish
  selected authority, one request charge/underlying record and unchanged typed
  delivery; no recursive or unselected call executes (REQ-034–035).
- Documentation and workflow choose shipped surfaces by journey and preserve
  explicit existing capability promises (REQ-032). Finding feedback remains
  HTTP-only through the UI under source revision 13, not a new MCP operation.

## Authority, prerequisites and exclusions

Update the relevant Agent/MCP projection sections of architecture/wyrd-design.md,
agent_docs/agent-surfaces.md, AGENTS.md and applicable workflow guidance as part
of this approved change before runtime behavior changes. Keep the existing
security ownership in architecture/wyrd-security-posture.md.

Experiment revision 15 REQ-010 still says current grants are rechecked within a
run; the narrower security authority and the maintainer's completed TASK-005
ruling say accepted run authority lasts to its deadline with grant revocation
at the next run. Reconcile that source contradiction before affected hosted
implementation; this contract records the agreed preserve-owner direction, not
permission to edit the approved Experiment spec or bypass its approval workflow.

Before MCP implementation, close the source UI TASK-008 review and integrate its
reviewed branch, or updated main if already landed, into this change. Preserve
uncommitted work through caller-authorized Git actions. Experiment TASK-006 starts
after this TASK-009 output; TASK-007/008 consume the compact hosted tool path.
No requirement to finish Experiment 006–008 before integration.

No database migration, provider-specific deferred-loading API, dynamic native
function injection, eager hosted shortlist, catalog-size toggle, mandatory manual
only list, new evaluation/benchmark platform, live A/B run, compatibility alias,
new CLI/SDK facade convenience method, or separate execution runtime. Keep public
MCP's agreed direct shortlist. Code execution remains optional.

## Provenance and revision

Revision 1 records the scope transfer plus the hosted extension, explicitly
approved by the maintainer on 2026-11-26.
Source inspected at `29a439af3d8237506c96daab1fb7d840615036ca`; source spec revision 13 supersedes revision 12's
MCP feedback assumptions. Specification approval does not initiate implementation. Exact
private data structures/modules and new test names remain implementation-owned.
