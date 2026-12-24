---
id: TASK-025
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-004, REQ-007, REQ-010]
depends_on: [TASK-024]
---

# Resume queued work with only stored values

[Design](../design/notes.md#acceptance-and-rollout) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 130–260 handwritten lines

Let a fresh in-memory host resume 024's `run_worker` from stored queue
and checkpoint values. Rebuild custody under a new claim. Use the same
decoder, queue and worker as the first run. Keep the recovery input
free of live handles and decoded state. No new storage format or
alternate execution loop. The separate case in 017 covers compaction.

## Acceptance

1. **REQ-001, REQ-003, REQ-004, REQ-007, REQ-010** In the Vala library submit a dependent graph. After a
   settled action with measurable spend, acknowledge
   a nonterminal checkpoint, then discard the engine and all live state.
   Start a fresh worker from stored values and a new claim alone. Compare
   next action, remaining budget and ordered outcome with uninterrupted
   execution. Count actual calls across both engines. A completed action
   must run once. Never pass the new worker a decoded live state.
