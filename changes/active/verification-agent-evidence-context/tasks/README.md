# Experiment review and context task packet

Contract: [spec revision 9](../spec.md), approved; it integrates the TASK-002 and
TASK-003 lines' revisions 7 and 8. The original eight outcome boundaries remain; the maintainer agreed
TASK-003A to replace the affected tracking core. Design: [finalized notes](../design/notes.md).
Owning architecture is updated. TASK-001, TASK-002, TASK-003 and TASK-003A are complete;
TASK-003's outcome was accepted through TASK-003A, and its review/remediation
records remain historical evidence. Planning does not implement or review production code.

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
| [TASK-005](TASK-005-artifact-inspection.md) | Artifact inspection | 002, 003A, 003B | Bounded verified content, provenance and rereads |
| [TASK-006](TASK-006-experiment-ui.md) | Approved Experiment UI | 004, 005 | Real screens consuming tracking and reader APIs |
| [TASK-007](TASK-007-agent-context-compaction.md) | Context accounting and compaction | 002, 005 | Budgeted continuation and pinned recovery |
| [TASK-008](TASK-008-experiment-review-smoke.md) | Connected review smoke | 004, 005, 007 | Offline queued proof and opt-in Luna command |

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

Each task's acceptance list is its implementation evidence record. Add actual
assertion locations, exact focused commands, observed RED/GREEN and limitations
there; do not create a second obligations/test ledger. New test names/selectors
are intentionally implementation-owned and must be recorded before RED. Existing
lanes are references to runners, not evidence of execution. Run narrow owning
checks during tasks; integrated change review owns full shipped-surface journeys.

The first scenario in each task starts with its real inputs and the smallest
observable missing behavior. Later entries add the required variants and failures.
No multi-writer admission subsystem, custom MCP auth scheme, automatic model-limit
registry or additional accounting/history store is approved. Owning architecture
records the maintainer-directed replacement; feature implementation follows the
approved spec revision stated above. TASK-003B has no spec prerequisite.
Implementation still needs runtime,
platform, resource and optional live-provider evidence; none was run during planning.
