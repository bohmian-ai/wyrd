# Experiment tracking, Artifact inspection and bounded Agent context

Status: finalized for TASK-003A by the maintainer's agreement and request to create
the task. Other finalized
design decisions remain intact. The maintainer approved spec revision 6 for
decomposition on 2026-11-20 and subsequently approved revision 7. [The spec](../spec.md)
now contains draft revision 8; revision 7 remains the last approved contract. The existing [storage design](experiment-storage.md),
[public interface](experiment-public-interface.md) and [Python example](python-run-example.md)
now carry the revised tracking direction. Draft schema/API amendments still require
specification approval; defaults identified as recommendations are not user approvals.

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
table-write completeness. The proposed [TASK-003A](../tasks/TASK-003A-experiment-storage-queries-table-outputs.md)
captures the connected change. Draft spec revision 8 and owning architecture now
record it, including inherited native identity Blooms and shared hardware queries.
Implementation still requires explicit approval of the amended spec.

## Problem and outcome

Data scientists publish results from notebooks, local development, CI or other
systems, often independently of a PR. A review Agent needs to discover the right
trial, list its files, download an original and consume actual plot pixels/table
cells with exact references. A long review must bound active model context and
continue safely after compaction. The UI lets a scientist inspect the same results.

## Implementation flow

Unchanged steps retain their prior approval. The tracking schema/read changes in
step 3 are agreed design direction recorded in draft spec revision 8.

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
metric identity and query changes are recorded in draft spec revision 8 pending
explicit approval; ordinary private coding choices remain implementation-owned.
No production code or provider calls were performed during this design handoff.
