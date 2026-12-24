---
id: TASK-032
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-5, ADM-3, STORE-1, AC-6]
depends_on: [TASK-030, TASK-021]
---

# Undo or complete voluntary workspace deletion

Use 021’s workspace lifecycle and 030’s cancellation and payment state. Keep removal with existing Bifrost, object, identity and metadata owners. Use the voluntary request time independently of delinquency.

**[Focused proof](README.md#focused-checks)** — Use platform lifecycle and Identity deletion cases against real isolated workspace data. Use fixture time, current holds and restart readback. Preserve protected resources. For the restore case use the [isolated restore procedure](../../../../architecture/operations/reliability-and-recovery.md#restore-ordering) and [deletion decisions outside the recovery point](../design/new_style/usage/anniversary-billing.md#L60).

## Acceptance

1. **BILL-5, ADM-3** — Require recent human workspace admin proof, typed name and immutable ID. Reject stale or mismatched confirmation. Show consequences and export, notify admins, stop renewal and fence ordinary activity immediately.

2. **BILL-5** — Undo during the 30-day window. Preserve accrued usage and ongoing expiry without silent resubscription. Recover pending removal on restart and block irreversible action until cancellation, payment and holds permit it.

3. **BILL-5, STORE-1** — After eligibility recheck, verify revoked access, fenced writes and removal across live owners. Track retained copies through backup expiry separately. A completed request alone cannot prove deletion.

4. **BILL-5, STORE-1** — Restore an isolated deployment from a consistent point when three populated workspaces were active. Since that point one deletion is pending, one completed and the third workspace is unaffected. Before admitting traffic, verify both later decisions have been reapplied from outside the rollback point. The pending workspace retains its original recovery deadline and activity fence. The removed workspace remains inaccessible. Verify the unaffected tenant can still read its data and confirmed billing and metering identities match the pre-restore records. A restart against current state cannot establish this.
