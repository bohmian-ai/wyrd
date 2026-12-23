# Specification and task boundaries

Status: retain the maintainer-selected eight outcome boundaries. Revision 7 is
the last approved baseline; draft revision 8 records the maintainer-agreed
TASK-003A replacement. Owning architecture and proposed task handoffs are updated;
explicit spec approval remains prerequisite to affected implementation.
The task packet and amendment prerequisite are in [tasks/README.md](../tasks/README.md).

## Proposed TASK-003A: experiment storage, queries and table outputs

Status: maintainer agreed and requested task creation. [TASK-003A](../tasks/TASK-003A-experiment-storage-queries-table-outputs.md)
follows TASK-003 and replaces its affected contracts and implementation. Preserve
TASK-003 and its review evidence as historical records. Spec revision 8 is draft;
owning architecture is updated. Approval of that revision precedes implementation.

The outcome is one coherent Bifrost experiment read model for scientists, SDKs,
the Experiment UI and direct SQL users:

- Replace the four tracking schemas with the five schemas in
  [experiment-storage.md](experiment-storage.md): Run revisions, typed parameters,
  Run/name metrics, separate hardware and exact Card associations. Include their
  declared daily partitions, physical sorts and targeted Blooms. Remove metric
  Model/Data context and retain those relationships on Run associations.
- Replace the affected HistoryReader SQL with composable parameter-bound queries:
  optional independent date bounds, selective child scans and joins, latest-metric
  aggregation, deterministic ordering and exact keyset cursor values. Cover all
  six documented SQL journeys, preserving no-Postgres-read and completeness rules.
- Deliver the shared native log_table operation: infer/validate and register the
  initial schema, reuse the Experiment-name/output table across versions and Runs,
  stamp identities and ingest Arrow batches through existing Bifrost machinery.
  Preserve the locked append, schema-conflict and transport-retry semantics.
- Update the shared client, contracts, affected shipped surfaces and language
  projections, tests and examples together. TASK-004 retains the full Python/TS
  recording experience; TASK-006 retains the production UI. Their dependencies
  and handoffs consume TASK-003A instead of the superseded core contract.

Agreed log_table integration: keep a
typed table_outputs list on Run metadata, with one logical output name and resolved
table identity per output. Its terminal revision also records each output's
accepted row total. Repeated appends reuse that entry; empty output still has an
entry with zero expected rows. Stamp the existing internal Run sequence on output
batches so reads can apply closed_sequence. Reuse Run coordination to fence close
against accepted output writes; completeness checks count their visible rows by
exact Experiment/Run and close boundary. Missing/degraded output reads cannot
establish completeness. A failed multi-batch delivery preserves accepted batches
and cannot silently become a successful finished Run. No extra publication table,
public publication identifier or per-call snapshot is introduced. The storage and
interface owners record this integration as finalized design, now captured by
draft revision 8 and owning architecture. Native outputs inherit identity Blooms;
hardware charts use the shared bounded Bifrost query path.

Verification follows the scientist journey: record and close a Run; discover its
Experiment; search/filter its Runs; query parameters and metric history; compare
Runs and rank by a metric; query native table outputs across Runs and versions.
Negative journeys cover tenant boundaries, schema conflicts, retry/partial
delivery, missing/degraded sources, pending-to-complete visibility and cursor
version pinning. Use the existing real SDK/server/Postgres/Bifrost test owners.
Benchmarks are outside this task. Any required database cleanup uses a forward
migration; do not rewrite an applied migration or silently discard stored data.

## One spec, eight outcome boundaries plus TASK-003A

Use one behavioral spec for the connected experiment publication/review and bounded-context outcome. Tool sources/MCP, experiment tracking, Artifact/UI consumption and compaction are sections, not separate change packets or approval chains.

1. External MCP registration: standard MCP client/authorization, runtime Mcp registry and server.toml bootstrap, existing secure credentials/private-origin policy and conflict behavior, demonstrated with real registration journeys.
2. Agent tool sources and execution: approved tool_sources/tool_names authoring and per-invocation name/version resolution, local Wyrd versus remote MCP binding, typed multimodal tool results and underlying authorization/budgets, demonstrated through internal/external tool calls.
3. Experiment tracking core: single-writer Run lifecycle, the revised five-table storage design, typed parameters, Run-scoped metrics, separate hardware, associations and composable time-aware read queries and shared Rust-client behavior, demonstrated through real Rust SDK/server/Bifrost journeys.
4. Experiment recording experience: first-class Python/TypeScript wrappers, typed/dictionary records, managed lifecycle, ordinary Artifact/Card publication helpers and portable hardware recording shared in Rust, demonstrated as complete scientist recording/readback journeys. This consumes the approved core rather than duplicating server logic.
5. Artifact inspection: bounded list/download/open, table/text/image/document readers and source continuation/provenance, through the shared typed result path; real tool/user journeys cover mounted, deferred-CI and discovered sources.
6. Approved Experiment UI: overview/comparison, metrics/parameters/plots/hardware/lineage and directory/preview workspace using real tracking/inspection APIs; fixture mock is the approved presentation reference, not the final server integration.
7. Context limits and compaction: approved defaults/configuration, full-request accounting, native/summary continuation, failure/stop behavior, charged allowances and journal/session resume with stable Artifact rereads.
8. Connected review smoke: one-Agent registered pipeline, two small recorded experiment Runs with plot/table Artifacts, observe.submit/wait, exact content/source assertions; credential-free native-mock mode and explicit low-cost gpt-6-luna-only live mode. Complete the inspect/compact/reread integration using bounded protocol fixtures rather than inflating the paid live smoke.

These eight are the selected outcome boundaries; TASK-003A revises the implemented
core under boundary 3. Each task contains its consumer, contracts, projections and
verification; do not multiply packets merely by language, crate or layer. Every
task includes its own relevant tests and error/negative journeys. Task 8 proves
the connected journey and is not a substitute for earlier task verification.
Capability parity is delivered deliberately by tasks 003A/004, with SDK-specific
lifetime tests owned by their language.

## Dependencies and handoff

MCP registration feeds Agent source binding. Tracking core feeds the recording
wrappers; source/media binding and tracking feed Artifact inspection. The UI uses
recording/inspection outputs; context recovery uses the typed content and pinned
reader path. The final smoke consumes recording, inspection and compaction outputs,
while the UI carries its own connected proof. See the task index for exact edges.

The simple single-writer lifecycle, standard MCP authorization, OpsML hardware
baseline and common Skald accounting are settled. Architecture alignment is
recorded in the owning documents. The revised storage design now declares physical layouts and read semantics;
private helpers and implementation tuning remain implementation-owned. Tasks
003A, 004 and 006 must consume the same amended schema/interface, including
metric-context removal and optional time bounds. Their task handoffs now record
this direction against draft spec revision 8, pending explicit approval. No implementation or runtime
verification occurred here.
