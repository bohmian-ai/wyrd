# Specification and task boundaries

Status: maintainer-selected eight-task decomposition of approved spec revision 6.
The executable packet is [tasks/README.md](../tasks/README.md).

## One spec, eight proposed tasks

Use one behavioral spec for the connected experiment publication/review and bounded-context outcome. Tool sources/MCP, experiment tracking, Artifact/UI consumption and compaction are sections, not separate change packets or approval chains.

1. External MCP registration: standard MCP client/authorization, runtime Mcp registry and server.toml bootstrap, existing secure credentials/private-origin policy and conflict behavior, demonstrated with real registration journeys.
2. Agent tool sources and execution: approved tool_sources/tool_names authoring and per-invocation name/version resolution, local Wyrd versus remote MCP binding, typed multimodal tool results and underlying authorization/budgets, demonstrated through internal/external tool calls.
3. Experiment tracking core: single-writer Run lifecycle, four Bifrost schemas, lifecycle/parameters/step metrics/associations/read queries and shared Rust-client behavior, demonstrated through real Rust SDK/server/Bifrost journeys.
4. Experiment recording experience: first-class Python/TypeScript wrappers, typed/dictionary records, managed lifecycle, ordinary Artifact/Card publication helpers and portable hardware recording shared in Rust, demonstrated as complete scientist recording/readback journeys. This consumes the approved core rather than duplicating server logic.
5. Artifact inspection: bounded list/download/open, table/text/image/document readers and source continuation/provenance, through the shared typed result path; real tool/user journeys cover mounted, deferred-CI and discovered sources.
6. Approved Experiment UI: overview/comparison, metrics/parameters/plots/hardware/lineage and directory/preview workspace using real tracking/inspection APIs; fixture mock is the approved presentation reference, not the final server integration.
7. Context limits and compaction: approved defaults/configuration, full-request accounting, native/summary continuation, failure/stop behavior, charged allowances and journal/session resume with stable Artifact rereads.
8. Connected review smoke: one-Agent registered pipeline, two small recorded experiment Runs with plot/table Artifacts, observe.submit/wait, exact content/source assertions; credential-free native-mock mode and explicit low-cost gpt-6-luna-only live mode. Complete the inspect/compact/reread integration using bounded protocol fixtures rather than inflating the paid live smoke.

These eight are the selected outcome boundaries. Each task contains its consumer, contracts, projections and verification; do not multiply packets merely by language, crate or layer. Every task includes its own relevant tests and error/negative journeys. Task 8 proves the connected journey and is not a substitute for earlier task verification. Capability parity is delivered deliberately by tasks 3/4, with SDK-specific lifetime tests owned by their language.

## Dependencies and handoff

MCP registration feeds Agent source binding. Tracking core feeds the recording
wrappers; source/media binding and tracking feed Artifact inspection. The UI uses
recording/inspection outputs; context recovery uses the typed content and pinned
reader path. The final smoke consumes recording, inspection and compaction outputs,
while the UI carries its own connected proof. See the task index for exact edges.

The simple single-writer lifecycle, standard MCP authorization, OpsML hardware
baseline and common Skald accounting are settled. Architecture alignment is
recorded in the owning documents. Physical layouts/helpers/private tuning remain
implementation-owned. No implementation or runtime verification occurred here.
