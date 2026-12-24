---
id: TASK-017
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [WF-1, WF-2, ADM-1, DATA-1, AC-4, AC-5]
depends_on: [TASK-016, TASK-013]
---

# Retry a failed delivery and inspect history

Use 013’s binding selection, 016’s destination controls and 012’s snapshots and scheduler. Reuse 012’s `OperatorWorker` snapshot resolution and extend retained reads. Keep test sends and permission audit separate.

**[Focused proof](README.md#focused-checks)** — Focus `server_verification/pg_operator_delivery` and Board. Extend the existing rotated-credential case with the same provider receipts. Reuse 012’s worker checks. Cover the public edit, replica handoff and retained outcomes here.

## Acceptance

1. **WF-1** — Edit a single binding through the selected Card. Reload its new version and compare the effective override, sibling and prior version. Use an inherited default for the retry case.

2. **WF-2** — Trigger a scheduled partial failure. Edit destination and template, rotate credentials and retry on another replica. Compare dispatch IDs. Only the eligible failure uses the frozen target and text with current credentials. A new dispatch uses the edit.

3. **WF-2, ADM-1** — Through the public controls disable a destination between attempts. Verify a refused outcome and no further provider contact. Preserve eligible retry and deduplication behavior. Page actual outcomes and separate tests, batch latest for visible rows, select detail on demand and hide unauthorized siblings, provenance and provider bodies.
