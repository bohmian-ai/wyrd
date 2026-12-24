---
id: TASK-028
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-2, AC-6, READ-3]
depends_on: [TASK-026]
---

# Free eligible storage while over quota

Use 026’s capacity and report. Extend `ObjectInventory` and existing File deletion by upload ID. Keep policy edits in 027 and whole-workspace deletion in 032.

**[Focused proof](README.md#focused-checks)** — Focus `server_verification/pg_hosted_files` and the Identity usage view. Use real ownership changes and a delayed authoritative measurement.

## Acceptance

1. **BILL-2, READ-3** — With over 100 items, enforce scope and eligibility before paging. Use one projection and at most one batched ownership lookup per page. Refuse stale, bound, foreign and unauthorized attempts without removing data.

2. **BILL-2** — Confirm eligible deletion above quota. Preserve unknown completion on interruption and pending refresh until measured. Removing 2 GiB from 10 GiB changes capacity to 8 GiB while 30 GiB accepted and the $20 historical estimate remain unchanged.
