---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-verification-retirement
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-004, REQ-005, REQ-009, REQ-012, REQ-013]
depends_on: [TASK-001]
---

# Submit one scheduled job and replay its original window

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
001 supplies the isolated dispatch path. Today [schedule admission](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs)
uses queue uniqueness and binding inspection searches completed jobs.
Use the [scheduler](../../../../crates/wyrd/wyrd-server-verification/src/scheduler.rs)
as the first consumer of the typed job and shared enqueue operation.
Other producers convert in 003–005. Keep general deletion off.

## Architecture

The scheduler chooses the window and guards the binding's due time.
The binding owns the next due time and latest admitted ID, creation time
and exact subject. Replace queue occurrence uniqueness and the search
through old jobs. The server attaches the acknowledged input once to a
typed job with tenant, ID, target, subject, authority, limits and provenance.
Reserve bounded queue and recording capacity before staging any input.
Commit the cursor, latest admission and job together. Keep one commit per
tenant batch, the existing Vala interfaces and direct verification path.
Fresh admission needs no Bifrost lookup.

## Acceptance

1. **REQ-001, REQ-002, REQ-005, REQ-009, REQ-012.** **Inspection and PostgreSQL integration.**
   Check [input handoff](../../../../crates/wyrd/wyrd-server-verification/src/history.rs)
   and [tenant writer](../../../../crates/wyrd/wyrd-server-verification/src/submissions.rs)
   for one shared enqueue path. Credit [the engine reservation unit case](../../../../crates/vala/vala-verify/src/engine/tests/admission.rs#L934)
   for both full sides. Verify the new handoff still uses that reservation
   before staging. If the adapter changes that ordering, exercise it at
   capacity and check zero staged input and no leaked slot. Extend
   prospective binding SQL and
   [concurrent scheduling](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L1462)
   without the old unique index. Race two claimants for 09:00, leaving
   another binding independently due. Count one committed job and one
   cursor advance. Rollback leaves neither. Check the latest ID in
   [binding status](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L2487)
   for tied database times and out-of-order completion. Measure one
   PostgreSQL read. A final cursor alone would hide duplicate jobs.
2. **REQ-002, REQ-004, REQ-005, REQ-012, REQ-013.** **Scheduler journey.**
   After 001, extend the [frozen-window case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/admission.rs#L286).
   Use competing scheduler replicas for one due window. Preserve the
   exact population and no claim before Scribe acknowledgement
   and revision-zero commit. Lose the admission reply, advance to a later
   window, remove the first published job and retry 09:00. Recover the
   original ID from matching proof. Delay proof and check no insert,
   cursor movement or latest-ID change. Measure only the prior-window
   fallback at one PostgreSQL and one Bifrost statement. Reuse existing
   skipped-occurrence and 001 delivery proof.
3. **REQ-005, REQ-012.** **Binding API journey.** Extend [scope checks](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L1926)
   with the latest job absent. An authorized reader gets that ID.
   A reader lacking the execution grant sees no ID. A caller lacking
   owner access is denied. This catches a leaked or lost ID without
   rerunning scheduler races through HTTP.
