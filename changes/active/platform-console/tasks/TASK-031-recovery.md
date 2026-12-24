---
id: TASK-031
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-5, BILL-3, STORE-1, AC-6]
depends_on: [TASK-030]
---

# Recover from a failed renewal without erasure

Use 030’s cycle and 029’s confirmed provider state. Apply the existing policy and authorization owners to delinquency. Voluntary deletion never follows from this clock.

**[Focused proof](README.md#focused-checks)** — Use the affected server policy cases and Identity recovery view. Use controlled fixture time, actual allowed and refused operations and administrator message receipts under the [notice schedule](../design/new_style/usage/anniversary-billing.md#approved--prolonged-nonpayment-on-hosted-workspaces). Keep PostgreSQL coordination time.

## Acceptance

1. **BILL-5** — On confirmed renewal failure verify the immediate admin notice and reminders on days 7 and 13. Even when confirmation is late, measure deadlines from the original due time. Preserve normal service until day 14, then stop renewals and refuse new ingest, uploads, execution starts and Gateway calls while allowing authorized reads, export, cleanup and recovery.

2. **BILL-5** — Keep the workspace unpaid. At day 30 verify subscription closure and restrict access to admin recovery, export, cleanup and payment. Check the dated closure and export notices delivered to admins on days 14, 30 and 83 against the original deadlines. Require a new subscription after closure and operator review at day 90. Duplicate events and outages cannot reset the clock or trigger erasure.

3. **BILL-5, BILL-3** — In the restricted period before closure, confirm settlement and repeat a previously blocked operation. Verify eligible access resumes with unchanged usage counters and that a separate workspace restriction still blocks its operation. A provider outage alone must never trigger delinquency.
