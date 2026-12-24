---
id: TASK-013
kind: implementation
status: proposed
spec: SPEC-verification-runtime
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-004, REQ-005, REQ-007, REQ-010]
depends_on: [TASK-012]
---

# Run the supervised worker and resume it from stored values

[Design](../design/notes.md#acceptance-and-rollout) · [Spec](../spec.md) · [Checks](README.md#how-to-verify-a-slice)

Connect [runtime startup](../../../../crates/wyrd/wyrd-server-verification/src/runtime.rs)
to the process engine's `run_worker`. Drive 012's operation through the
existing [claim loop](../../../../crates/wyrd/wyrd-server-verification/src/claims.rs),
[renewal](../../../../crates/wyrd/wyrd-server-verification/src/leases.rs) and
[settlement](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1260).
Implement claim, renewal and release in both queue adapters. The host
supervises and owns PostgreSQL time, batching, fences and downstream
dispatch. Vala decides retry, release and settlement. Preserve Operator work.

The in-memory queue must drive real submissions and issue fresh claim
tokens. Reconstruct a worker from stored queue and checkpoint values
alone using the production decoder and worker. Keep the restart proof
with this first complete worker. No alternate loop or new storage format.

## Acceptance

1. **REQ-001, REQ-005, REQ-007, REQ-010** Use the existing [renewal](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L4780)
   and [shutdown](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs#L3278) cases. Loss of
   the token stops new effects and stale commits. Shutdown takes no
   new claims, releases late claims, drains within grace and releases
   abandoned work for reclaim. Observe the same identity afterwards.
   Inspect one supervised engine with no duplicate claim loop. Preserve
   fairness, capacity, metrics and dispatch through the integrated checks.
2. **REQ-001, REQ-003, REQ-004, REQ-007, REQ-010** In the Vala library submit a dependent graph. After a
   settled action with measurable spend, acknowledge
   a nonterminal checkpoint, then discard the engine and all live state.
   Start a fresh worker from stored values and a new claim alone. Compare
   next action, remaining budget and ordered outcome with uninterrupted
   execution. Count actual calls across both engines. A completed action
   must run once. Never pass the new worker a decoded live state.
