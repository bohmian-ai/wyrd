---
id: TASK-024
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-005, REQ-007, REQ-010]
depends_on: [TASK-023]
---

# Supervise the Vala worker with the existing host loop

[Design](../design/notes.md#host-contract) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice) · 170–310 handwritten lines

Connect [runtime startup](../../../../crates/wyrd/wyrd-server-verification/src/runtime.rs) to `run_worker` on the
process engine, driving 023's per-claim operation.
Add claim, renewal and release to both implementations. The in-memory
queue must run real submissions through settlement with claim tokens.
The server uses the existing [shared loop](../../../../crates/wyrd/wyrd-server-verification/src/claims.rs),
[renewal](../../../../crates/wyrd/wyrd-server-verification/src/leases.rs) and [settlement](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1260).
The server retains supervision, PostgreSQL time, batching, fences and
downstream dispatch. Vala selects retry, release and settlement.
Leave Operator scheduling and submission behavior alone.

## Acceptance

1. **REQ-001, REQ-005, REQ-007, REQ-010** Use the existing [renewal](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L4780)
   and [shutdown](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L3278) cases. Loss of
   the token stops new effects and stale commits. Shutdown takes no
   new claims, releases late claims, drains within grace and releases
   abandoned work for reclaim. Observe the same identity afterwards.
   Inspect one supervised engine with no duplicate claim loop. Preserve
   fairness, capacity, metrics and dispatch through the integrated checks.
