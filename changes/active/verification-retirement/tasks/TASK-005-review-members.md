---
id: TASK-005
kind: implementation
status: in_progress
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-004, REQ-005, REQ-007, REQ-009, REQ-012]
depends_on: [TASK-002]
---

# Resume a GitHub review after its jobs have gone

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
Use 002's job operations for the [webhook and explicit review](../../../../crates/wyrd/wyrd-server-verification/src/github_pull_requests.rs).
Today [membership and comparison](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs)
come from queue rows. Keep the approved membership metadata with GitHub.
Reuse existing Bifrost review and delivery records. No graph replay or
new review history. Use the `server_registry` journey target here.

## Architecture

The GitHub producer owns review generations, frozen membership, keys,
supersession and comparison references in the approved PR member table.
Remove PR decisions and extraction flags from queue operations. The queue
only reserves, activates, cancels and completes typed jobs. Use 001's
winner decision in the same transaction. Keep source content and distinct
delivery outcomes in Bifrost. Preserve current authorization and the
existing provider adapter.

## Acceptance

1. **REQ-001, REQ-002, REQ-005, REQ-007, REQ-009, REQ-012.** **PostgreSQL
   integration.** Add the prospective member mapping. Extend [reservation
   and supersession](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L4562).
   Commit generation, members, latest binding and reservations together.
   Rollback leaves none. A reservation cannot run before activation.
   Race late input with replacement, deactivation, refusal and cancellation.
   Check zero obsolete claims, tenant isolation and ordered current and
   requested membership at one statement each.
2. **REQ-002, REQ-007, REQ-009, REQ-012.** **Same SQL owner.** Extend the
   [baseline](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L4968)
   and [extraction parity](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L5193)
   cases after removing the previous job. Check exact-version preference,
   eligible prior source and the winning member marker in both completion
   paths. Stale, refused or rolled-back work cannot become the baseline.
   Reuse the existing extraction journey for provider behavior. No GitHub
   calls are needed to prove ordering or SQL atomicity.
3. **REQ-004, REQ-007, REQ-012.** **Review journey.** Extend [signed webhook
   and explicit review](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_github_pull_requests.rs)
   where a real redelivery can create another generation. Lose the
   admission reply, redeliver, remove completed jobs and restart. After a
   head or policy change repeat the explicit key. Compare original ordered
   member IDs and generation, with no new activation. Revoke a required
   member grant and retry that key with the jobs still absent. Deny access
   without disclosing membership or creating work. Delivery checks cannot
   prove authorization of the caller. Keep the supersession matrix in entry 1.
4. **REQ-007, REQ-012.** **Delivery journey.** Extend [missing-outcome recovery](../../../../crates/wyrd/wyrd-testing/tests/server_registry/pg_github_delivery_history.rs#L273)
   with the parent absent. Observe actual sends, unchanged report
   references and cancellation before input. A missing cancellation
   outcome cannot replace a normal outcome or rerun verification.
   Reuse current access-loss, generation-change and read-cost cases
   where equivalent. Verify retained inspection has no per-member
   lookups. 006 owns approval receipt replay.
