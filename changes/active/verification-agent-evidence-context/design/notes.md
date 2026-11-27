# Experiment tracking, Artifact inspection and bounded Agent context

The maintainer agreed and requested the TASK-008 extension on 2026-11-26:
one smoke test per supported Artifact format, one Verifier with four independent
Agent requirements (OpenAI Chat, OpenAI Responses, Anthropic Messages, Gemini
GenerateContent), and all supported read kinds in offline and explicitly selected
live modes. Each check lists, downloads and opens the uploaded Artifact through
the discovery controls. Bifrost tool records/spans correlate the execution;
captured gateway request/response payloads and resolved binary references prove
delivery, and independent facts/citations check the answer. Reuse existing capture
policy/storage, restore fixture changes and report measured per-case live outcomes.
Spec revision 17 and TASK-008 scenarios 6–8 record this approved extension; the
original native Experiment and independent MLflow journeys keep their OpenAI-only
live scope. No paid calls or production changes are part of this revision.

Status: finalized for the agreed MCP/hosted-discovery transfer and remaining-task
reconciliation. Previously finalized Experiment outcomes remain settled.
The [integration research](mcp-integration-proposal.md) preserves branch evidence;
the [hosted discovery design](hosted-tool-discovery.md) records the agreed fixed
search/describe/invoke controls and supersedes explicit-selection-first advice.

The maintainer authorized correction of the erroneous pre-discovery merge gate
and stale grant-freshness wording. The transferred
[TASK-009 packet](../../tool-discovery/tasks/README.md) uses approved discovery
revision 2; Experiment revision 16 aligns REQ-010 to accepted-run authority.
TASK-009 can start here without source UI TASK-008 completion/live proof or a
source merge. Deliver it against the current catalog, then converge branches
before Experiment TASK-006 and reconcile additional operations at integration.

Protected calls retain accepted run authority to its deadline; grant revocation
takes effect at the next accepted run. Current external source revocation remains
independent. This matches the existing security owner and completed TASK-005
ruling; the earlier contract contradiction is resolved. No production code or
Git history changes are part of this document correction.

The maintainer agreed the full log_table remediation and
wyrd-types extraction on 2026-11-24 and requested the existing remediation
packet be revised. Previously agreed unrelated decisions remain intact.

The maintainer approved spec revision 6 for decomposition on
2026-11-20. Two lines then revised [the spec](../spec.md) independently, each
numbering its revisions 7 and 8: the TASK-002 line and the TASK-003 line. All four
are approved, and revision 9 (approved 2026-11-23) integrates them without adding
behavior. Revision 10 records the maintainer-directed alignment with the merged
authorization parent on 2026-11-23: retain accepted identities and the fixed
permission ceiling. Revision 16 corrects its stale current-grant wording:
protected actions check accepted run authority, with grant revocation effective
at the next accepted run.
TASK-004–007 retain this revision's unchanged feature outcomes.
The maintainer subsequently requested one additional TASK-008 live scenario in
revision 11: record in real MLflow, register its external MCP endpoint as an Mcp
Card, and have a queued Agent-backed Verifier query and analyze metrics and plot
content. It has its own opt-in command outside core integration/default smoke;
unaffected task assignments remain unchanged.
The existing [storage design](experiment-storage.md),
[public interface](experiment-public-interface.md) and [Python example](python-run-example.md)
carry the TASK-003A tracking direction.

Locked log_table decisions: the maintainer explicitly agreed and requested these
be locked. log_table appends queryable Bifrost rows, automatically registers its
initial inferred/explicit schema/table, and stamps Experiment UID/name/version
plus managed Run ID. One table per Experiment name/output is reused across all
versions/Runs; schema/layout arguments are optional. No Data Card, table routing
override, publication_id, per-call snapshot or publication metadata table.
Existing batch identities handle transport retries. The
[public-interface owner](experiment-public-interface.md#warehouse-native-log_table-locked-decisions)
records the full flow. The maintainer also agreed Run metadata table_outputs,
terminal accepted row totals per output and existing sequence/close fencing for
table-write completeness. The [TASK-003A](../tasks/TASK-003A-experiment-storage-queries-table-outputs.md)
captures the connected change. Spec revision 8 (TASK-003 line) and owning architecture
record it, including inherited native identity Blooms and shared hardware queries.

The maintainer also agreed the TASK-002 external-tool authorization and recording
clarification on 2026-11-21; it is recorded below.

## Problem and outcome

The maintainer rejected the current log_table implementation on 2026-11-24 and
requested a full reuse proposal before it is added to remediation. The agreed
constraints are one Rust source of truth in wyrd-client, thin language wrappers,
reuse of existing framework adaptation and canonical Bifrost/queue delivery,
and shared ExperimentRun ownership of correlation/completion. Separate language
implementations and duplicated existing logic are rejection conditions.
[Log-table remediation design](log-table-remediation.md) records the agreed
flow, evidence, affected owners and closure proof. The maintainer also requires
deletion of the rejected language-specific logic, reuse/extension of existing
tests, and an independent review sweep for stale logic. The
[revised R2](../review/task-004-r1-fc92e09b2-20261124/TASK-004-R2-preserve-partial-table-failure.md)
carries this work; it replaces the earlier narrow partial-failure correction.
This design/planning handoff performs no implementation.

Data scientists publish results from notebooks, local development, CI or other
systems, often independently of a PR. A review Agent needs to discover the right
trial, list its files, download an original and consume actual plot pixels/table
cells with exact references. A long review must bound active model context and
continue safely after compaction. The UI lets a scientist inspect the same results.

## Implementation flow

Unchanged steps retain their prior approval. The tracking schema/read changes in
step 3 are agreed design direction recorded in spec revision 8 (TASK-003 line).

1. A scientist starts a fresh tracking Run under a named/versioned Experiment,
   records parameters and step metrics, publishes ordinary Artifact snapshots and
   links exact Model/Data Cards. Experiment is the comparison group; Run is one
   explicit trial. One active writer is supported; unfinished work resumes
   sequentially. States are running/finished/failed/killed; terminal Runs stay closed.
2. Shared wyrd-client owns bounded buffering, automatic periodic delivery,
   publication and portable hardware sampling. Python/PyO3 and TypeScript/native
   wrap Rust. Managed exit drains before terminal completion, without public flush.
   Local acceptance, server acceptance and visibility are distinct. Sampling
   limitations are nonfatal; delivery failure cannot become successful completion.
3. The revised storage design uses five tenant-local Bifrost tables: runs,
   parameters, user metrics, hardware and associations. Metrics belong to Run/name;
   exact Model/Data remain Run associations. Native parameter columns, readable
   identities, optional time filters and composable bound SQL serve scientist,
   UI and direct Query UI reads. PostgreSQL tracking state remains write
   coordination only. Existing storage.objects and declared manifest/object-storage
   authorities stay intact. No summary framework, admission ledger, writer lease,
   heartbeat or takeover subsystem is introduced.
4. Operators register independently deployed Streamable HTTP MCPs through
   server.toml or users declare Mcp Cards at runtime. Use the official SDK and
   standard MCP authorization, including protected and unprotected servers. No
   custom credential/header schema, stdio spawning, dedicated MLflow connector or
   raw-API mapping. Existing secure tenant-bound credentials and screened/pinned
   destinations apply; only operators may allow private origins.
5. Agent tool_sources selects trusted Wyrd and/or external MCP catalogs alongside
   optional tool_names. Name-only MCP selection pins latest Active once per
   invocation. Internal hosted calls invoke shared domain handlers directly;
   external calls reuse official MCP transports. Selection grants no permission.
6. Entity-owned artifacts.list_files/download/open share readers across mounted,
   deferred-CI, discovered and admitted external content. Download verifies original
   bytes into /work. Open returns actual bounded pixels/cells/text plus identities,
   locations, continuation and limitations through one typed result path. No
   arbitrary URL fetch or browser execution; HTML rendering is isolated UI behavior.
7. The approved Svelte screens use real tracking/inspection APIs, existing styling
   and charts: comparison, metrics, parameters, directory/viewer, plots, hardware
   and lineage. Full-row selection, real recorded points and tooltips are locked.
8. One Skald context-accounting owner serves all Agent loops. ContextUsage contains
   input_tokens, reserved_output_tokens and exact/conservative method. Adapters
   supply only model-specific math over the actual complete outgoing request.
   Defaults: 300000 tokens, compact, 90 percent trigger; authors can override.
   Native compaction is preferred; otherwise a bounded same-model summary preserves
   instructions, task, complete exchanges and exact reread references. Recount
   before committing; preserve journal continuation and charge actual usage/time.

## Interfaces and reuse rationale

[Public interface](experiment-public-interface.md) explains typed Metric/Parameter
objects plus dictionary convenience, explicit handles, the Rust start builder and
language projections. Python-only log_model accepts Cards/exact references; Rust
and TypeScript use log_card. log_table publishes queryable Bifrost data and appends Run-correlated rows; actual files use log_artifact. [Storage](experiment-storage.md)
owns field schemas, physical layouts, SQL relationships and data flow. [Tool flow](agent-evidence-tools.md) and
[remaining mechanics](remaining-mechanics.md) explain shared direct/remote dispatch,
source selection and standard MCP. [Preview mechanics](artifact-preview-mechanics.md)
and the [Svelte mock](mock/README.md) establish the approved UI.

Reuse the existing Cards declaration/storage, Bifrost Scribe/Oracle, hosted
workspace/resource/custody, Skald tools/providers/journal/session and SDK transport
owners. The current JSON-only tool result cannot deliver dynamic pixels; extend
that shared result path rather than duplicating prompt/media execution. Existing
Experiment authored summaries cannot own mutable tracking history; derive them
from recording. Existing Wyrd-authenticated MCP decoration serves clients of Wyrd,
not arbitrary external integration authorization; keep those authorities distinct.

OpsML's local HardwareMetrics/HardwareMetricLogger and background queue were
inspected. Reuse their portable sysinfo CPU/memory/network meanings; add process
resident memory and disk I/O. Network values are interval bytes, not rates or
process-exclusive traffic. Actual platform measurements remain implementation proof.

## Observable success and costs

[Scenarios](observable-scenarios.md) cover each real user/Agent flow, including
selection stability, denied/unsupported/over-limit reads, lifecycle failures,
native/fallback/stop/recovery compaction and inspect A → compact → reread A while
B finishes. [The task index](../tasks/README.md) decomposes that flow into eight
outcomes with their own proof. The final public Python smoke records two tiny
Runs, registers one review Agent, observe.submit/waits through the real gateway,
and asserts facts found only in the selected plot/table. Default mode uses native
mocks without credentials; opt-in live mode uses only OpenAI gpt-6-luna with
bounded calls/output and reported aggregate usage. No live compaction inflation.

Tracking visibility stays eventual; missing retained bytes and unsupported readers
or accounting are explicit. Context policy does not discover provider capacity.
Native continuation is provider-bound. No performance, vision reasoning or
supported-platform measurement has been established by the UI mock or planning.

## Authority and handoff

The approved Experiment/Agent/Mcp/workspace changes are recorded in
architecture/wyrd-design.md, tracking ownership in architecture/bifrost-design.md,
and standard external MCP/private-origin policy in
architecture/wyrd-security-posture.md. The original handoff settled this packet;
the TASK-003 schema/read-contract scope is now revised in the existing storage/interface/example owners
linked above. Unaffected finalized decisions remain intact. Its proposed schema,
metric identity and query changes are recorded in approved spec revision 8 (TASK-003 line); ordinary private coding choices remain implementation-owned.
No production code or provider calls were performed during this design handoff.

## TASK-002: agreed external-tool authorization and recording clarification

The maintainer agreed this design on 2026-11-21. The rest of the approved design
remains settled. Spec revision 7 is approved and the owning security and public
tool-call authority sections are aligned; affected TASK-002 scenarios await update.

The author selects an external catalog, but selection must not authorize sending
arguments to it using integration credentials. REQ-010 requires that separation;
the existing exact invocation gate and call record cannot identify external tools:
[`PermissionScope::Tool`](../../../../crates/wyrd-spec/src/auth/permission_scope.rs)
accepts only `BuiltinTool`, as does
[`ToolCallRecord.tool`](../../../../crates/wyrd-spec/src/verification/execution.rs).
This is a security and retained wire-contract decision, not a private adapter
choice. The missing benchmark and hosted-media proof are separate implementation
and evidence gaps; they do not require changing the promised outcome.

Agreed extension:

- Keep `tool:invoke`. Extend its typed tool identity to distinguish a built-in
  from an external tool identified by the exact tenant-local Mcp Card UID and
  upstream tool name. Reuse that identity in call records; retain the pinned exact
  Mcp Card reference as provenance. A displayed qualified name alone is not identity.
- An exact grant covers only that tool on that exact registration. It does not
  follow a new Mcp version or authorize newly discovered tools. Existing `All`
  grants keep their ordinary meaning: every tool under `tool:invoke`, including
  external tools. This broad-grant consequence must be explicit in the revision.
- Bind the source and schemas once; before each call use the accepted invocation
  authority for the ordinary exact permission check and non-blocking audit, then
  enforce current source availability/revocation, destination policy and bounds.
  Only then send arguments through the existing MCP transport and integration
  credentials. Retain the execution's accepted identities and fixed ceiling;
  check accepted run authority through the shared owner. Later grants cannot
  widen it; grant revocation takes effect at the next accepted run, bounded
  by the running execution's deadline. Source revocation remains independent.
  Never forward Wyrd tokens to the external server.
- Record the external identity and existing arguments, recipient, delivered-output
  digest/bytes and error through the existing recording owner. A refused call sends
  no upstream request and returns no source content. Preserve typed media in the
  shared result path.

This reuses the permission, audit, dispatch and evidence owners without a separate
MCP permission resource, per-tool Cards or a second logging pipeline. The cost is
explicit grants for each selected tool/version unless a broad grant is intended.
It reaches contract definitions, permission coverage/validation, hosted remote
dispatch, audit/record consumers, SDK projections and their tests.

Proof: a real registered MCP journey permits the exact granted tool, refuses a
readable-but-ungranted tool before any outbound call, retains exact identity across
recovery, and refuses a revoked source. Assert both permission audit and tool-call
records, version/tool isolation and broad-grant coverage; finish the existing
hosted media, workspace-isolation and overhead scenarios separately.

Handoff: revision 7 records REQ-010/013 and its acceptance observations, and the
owning security and public-contract sections are aligned. `$wyrd-plan` next updates
affected TASK-002 scenarios without discarding existing evidence. No material
design questions remain; private Rust
layout and serialization mechanics belong to implementation within the agreed
typed identity and coverage semantics. Verification must exercise the connected
flow described above. No production code was changed by this clarification;
spec approval and implementation remain separate.
