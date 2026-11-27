# Experiment review and context task packet

Contract: [Experiment spec revision 17](../spec.md), recording the maintainer's
approved provider/format Artifact smoke extension. TASK-008 references revision
17; TASK-006–007 retain their unchanged revision-16 assignments. Native Experiment
and independent MLflow smoke outcomes remain intact, alongside the new four-Agent
Artifact matrix with Bifrost gateway payload proof.
Revisions 12–15's cast work remains completed input, not work to repeat.
Historical completed-task and review evidence retains its original assignment.

The [tool-discovery packet](../../tool-discovery/tasks/README.md) owns transferred
TASK-009 under approved discovery revision 2. It is ready to start here against
the actual existing tool catalog and completed bound-tool/recording/reader
capabilities. Source UI TASK-008 completion, live GitHub proof and a source merge
are not prerequisites. The original source TASK-009 remains superseded.

Deliver discovery here, then converge the branches before Experiment TASK-006;
reconcile additional operations and verify affected seams at integration.
TASK-007 consumes discovery/inspection; TASK-008 consumes recording, inspection,
discovery and compaction without requiring UI completion. Source UI TASK-008 and
this packet's downstream TASK-008 are different tasks.

REQ-010 now matches the narrower security authority and completed TASK-005
ruling: accepted run authority stays fixed through its deadline; grant revocation
takes effect at the next accepted run. Current external source revocation remains
independent. The previously recorded contract blocker is resolved.

Design: [notes](../design/notes.md) and the
[finalized hosted discovery design](../design/hosted-tool-discovery.md).
TASK-001/002/003/003A are complete; TASK-003's outcome was accepted through 003A.
Planning changes no production code or historical review verdict.

TASK-003B and its recovery-proof remediation passed
[task review](../review/task-003b-r1-cebcf8689-20261123/verdict.md) at
`cebcf868973965e9d22880b7dfc973dd32711fcb`. This is the verified parent baseline
for remaining work; no new merge or spec-approval prerequisite is introduced.
Accepted identity/permission ceilings remain fixed under revision 16's
accepted-run rule; there is no unresolved grant-freshness choice. Per-Experiment authorization remains a
separate follow-up. Historical completed-task and review evidence is unchanged.

Maintainer direction (2026-11-23): benchmarks are not required for this change
packet or its remediation tasks. This supersedes earlier benchmark/overhead
measurement requirements in packet and review instructions. Existing measurements
remain historical diagnostic evidence; no benchmark run, comparison or additional
performance instrumentation is required for task acceptance. Functional, security
and resource-bound checks remain required.

A scientist records trials; an Agent discovers and inspects their outputs; the UI
shows the same records; long reviews compact and reread pinned material. The eight
outcomes below preserve the agreed decomposition without separate specs or tasks
per language/layer. Each task includes its affected contracts, projections and proof.

| Task | Outcome | Depends on | Delivered output |
|---|---|---|---|
| [TASK-001](TASK-001-external-mcp-registration.md) | External MCP registration | — | Exact registered connection and upstream catalog |
| [TASK-002](TASK-002-agent-tool-sources.md) | Agent tool sources and typed execution | 001 | Pinned local/remote bindings and model-visible content |
| [TASK-003](TASK-003-experiment-tracking-core.md) | Experiment tracking core | — | Run recording, queries and four Bifrost tables |
| [TASK-003A](TASK-003A-experiment-storage-queries-table-outputs.md) | Revised tracking storage, queries and native table outputs | 003 | Five tracking tables, composable reads and shared native log_table core |
| [TASK-003B](TASK-003B-merge-authorization-parent.md) | Integrate the authorization parent before more tracking work | 002, 003A | Verified permissions/KMS/Bifrost integration baseline; direct-instruction task without spec or TDD |
| [TASK-004](TASK-004-experiment-recording-sdks.md) | Recording SDKs, publication and hardware | 003A, 003B | Published outputs and scientist recording journeys |
| [TASK-004A](TASK-004A-standard-sdk-projections.md) | Correct and verify the rejected SDK projections | 003A, 003B; current 004 implementation is input | Native Python records/handle and verified standard TypeScript projections |
| [TASK-004-R2](../review/task-004-r1-fc92e09b2-20261124/TASK-004-R2-preserve-partial-table-failure.md) | Replace rejected log_table paths with shared canonical ingestion and delete stale logic | 004-R1 candidate as input | One Rust operation, extracted shared dtype mapping, canonical bounded delivery, thin SDK projections and deletion evidence |
| [TASK-004-R6](../review/task-004-r5-0b29b08c8-20261124/TASK-004-R6-port-complete-cpp-cast.md) | Port the entire pinned C++ cast operation into the existing Arrow Rust dispatcher | 004-R5 candidate as input | Reference-conformant opt-in cast, translated/differential C++ cases and shared log_table journey proof; replaces the held dictionary-only correction |
| [TASK-005](TASK-005-artifact-inspection.md) | Artifact inspection | 002, 003A, 003B, 004A | Bounded verified content, provenance and rereads |
| [TASK-006](TASK-006-experiment-ui.md) | Approved Experiment UI | 004, 005 | Real screens consuming tracking and reader APIs |
| [TASK-007](TASK-007-agent-context-compaction.md) | Context accounting and compaction | 002, 005 | Budgeted continuation and pinned recovery |
| [TASK-008](TASK-008-experiment-review-smoke.md) | Connected review and Artifact smoke | 004, 005, 007; discovery 009 | Native queued proof, four-Agent provider/format matrix with gateway payload evidence, and independent opt-in MLflow/MCP live smoke |

MCP registration and tracking core are independent roots. Source binding consumes
registration; publication wraps tracking; inspection consumes tracking and source/
media execution. UI consumes recorded outputs and readers. Context recovery uses
inspection's pinned material. The final headless smoke consumes recording,
inspection and context outputs; it does not depend on UI completion. All eight
outcomes and the TASK-003A replacement must be delivered before the whole change
is complete. TASK-006 consumes the revised core transitively through 004/005;
TASK-008 retains actual file-based plot/table inspection while native table rows
use Bifrost queries. Native log_table does not create a downloadable JSON Artifact.

Maintainer direction (2026-11-23): TASK-003B is one integration task, requires no
spec or TDD, and precedes resumed experimentation tracking work. It preserves the
existing outcomes rather than adding another feature requirement. Its regression
evidence replaces the normal RED/GREEN record for that task only.
Both direct consumers of the tracking core, TASK-004 and TASK-005, depend on this
integrated baseline; later tasks consume it through their existing dependencies.

Maintainer direction: both current TASK-004 SDK integrations are rejected until
they follow Wyrd conventions. TASK-004A corrects that boundary under the existing
contract; it adds no feature outcome. Complete it before TASK-004 acceptance and
TASK-005 execution. Preserve TASK-004's historical test results without treating
them as approval of its rejected dictionary/native projection design. TypeScript
keeps conforming N-API wrappers and generated types; it must demonstrate its
own standard rather than imitate Python or receive an automatic pass.

Each task's acceptance list is its implementation evidence record. Add actual
assertion locations, exact focused commands/results, observed pre-fix failures
when available and limitations there; do not create another ledger or manufacture
RED history. New test names/selectors are implementation-owned and recorded once
the tests exist. Scenarios may be batched; no per-scenario execution order is required. Existing
lanes are references to runners, not evidence of execution. Run narrow owning
checks during tasks; integrated change review owns full shipped-surface journeys.

Scenarios use real predecessor inputs and observable assertions, including
required variants and failures. Reuse unchanged passing proof; use focused affected
verification without routine baseline suites or overlapping owner lanes.
No multi-writer admission subsystem, custom MCP auth scheme, automatic model-limit
registry or additional accounting/history store is approved. Owning architecture
records the maintainer-directed replacement; feature implementation follows the
approved spec revision stated above. TASK-003B has no spec prerequisite.
Implementation still needs runtime,
platform, resource and optional live-provider evidence; none was run during planning.
