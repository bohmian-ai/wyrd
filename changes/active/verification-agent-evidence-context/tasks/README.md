# Experiment review and context task packet

Contract: [spec revision 6](../spec.md), approved by the maintainer's request to
create these eight tasks on 2026-11-20. Design: [finalized notes](../design/notes.md).
Task status is proposed; this packet does not implement or review production code.

A scientist records trials; an Agent discovers and inspects their outputs; the UI
shows the same records; long reviews compact and reread pinned material. The eight
outcomes below preserve the agreed decomposition without separate specs or tasks
per language/layer. Each task includes its affected contracts, projections and proof.

| Task | Outcome | Depends on | Delivered output |
|---|---|---|---|
| [TASK-001](TASK-001-external-mcp-registration.md) | External MCP registration | — | Exact registered connection and upstream catalog |
| [TASK-002](TASK-002-agent-tool-sources.md) | Agent tool sources and typed execution | 001 | Pinned local/remote bindings and model-visible content |
| [TASK-003](TASK-003-experiment-tracking-core.md) | Experiment tracking core | — | Run recording, queries and four Bifrost tables |
| [TASK-004](TASK-004-experiment-recording-sdks.md) | Recording SDKs, publication and hardware | 003 | Published outputs and scientist recording journeys |
| [TASK-005](TASK-005-artifact-inspection.md) | Artifact inspection | 002, 003 | Bounded verified content, provenance and rereads |
| [TASK-006](TASK-006-experiment-ui.md) | Approved Experiment UI | 004, 005 | Real screens consuming tracking and reader APIs |
| [TASK-007](TASK-007-agent-context-compaction.md) | Context accounting and compaction | 002, 005 | Budgeted continuation and pinned recovery |
| [TASK-008](TASK-008-experiment-review-smoke.md) | Connected review smoke | 004, 005, 007 | Offline queued proof and opt-in Luna command |

MCP registration and tracking core are independent roots. Source binding consumes
registration; publication wraps tracking; inspection consumes tracking and source/
media execution. UI consumes recorded outputs and readers. Context recovery uses
inspection's pinned material. The final headless smoke consumes recording,
inspection and context outputs; it does not depend on UI completion. All eight
outcomes must be delivered before the whole change is complete.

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
has been aligned with those settled decisions. Implementation still needs runtime,
platform, resource and optional live-provider evidence; none was run during planning.
