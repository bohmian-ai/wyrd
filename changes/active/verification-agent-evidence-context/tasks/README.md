# Experiment review and context task packet

Contract: [spec revision 8, draft](../spec.md); revision 7 remains the last approved
baseline. The original eight outcome boundaries remain; the maintainer agreed
TASK-003A to replace the affected tracking core. Design: [finalized notes](../design/notes.md).
Owning architecture is updated. TASK-003A and affected downstream tasks target
revision 8 and remain proposed pending explicit approval of that contract. TASK-003 and its review/remediation records remain historical
evidence. Planning does not implement or review production code.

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
| [TASK-004](TASK-004-experiment-recording-sdks.md) | Recording SDKs, publication and hardware | 003A | Published outputs and scientist recording journeys |
| [TASK-005](TASK-005-artifact-inspection.md) | Artifact inspection | 002, 003A | Bounded verified content, provenance and rereads |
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
records the maintainer-directed replacement; implementation still requires
approval of draft revision 8. Implementation still needs runtime,
platform, resource and optional live-provider evidence; none was run during planning.
