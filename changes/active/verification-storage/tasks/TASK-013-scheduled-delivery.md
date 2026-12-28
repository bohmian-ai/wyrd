---
id: TASK-013
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-005, REQ-009, REQ-010, REQ-012, REQ-015]
depends_on: [TASK-002, TASK-003, TASK-004]
---

# Deliver one scheduled verdict while publication catches up

[The selected schedule case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/admission.rs#L286)
already proves the frozen window, cursor and terminal publication.
Complete [the handoff to Operator](../design/notes.md#5-deliver-the-scheduled-verdict-independently-of-publication)
through the existing scheduler, settlement, publisher and delivery owner.
Keep reaction attempts separate from verification history. Apply
[shared proof](TASK-001-hosted-restart.md#shared-proof).

## Acceptance

1. **REQ-001, 005, 009, 010.** Use the due binding in
   [failed_verdict_fans_out_to_every_provider_independently](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_operator_delivery.rs#L773)
   with the selected store and real scheduler. Delay lifecycle visibility
   independently of history as in 004. Hold the terminal lifecycle through
   item 2. Require a completed live result while SQL lacks that result ID.
   An unrelated prior row cannot satisfy either observation.
2. **REQ-009, 012, 015.** In the same journey keep a failing destination
   beside a successful one. Before release, require both receiver requests
   and their independent success and failure states for that execution.
   Release publication and require the same result ID and verdict in SQL.
   Another tick must leave one occurrence, unchanged report and dispatch
   identities, and no repeated judgment or duplicate delivery. Reuse the
   existing retry cases and 003's lost-acknowledgement proof.
3. **REQ-010, 012.** At activation confirm
   `test_docsite_scheduled_verification_example` against the ordinary
   Python server. Require the real schedule to publish the passing then
   failing windows. A catalog failure is a setup or service error to
   diagnose, never evidence of a verdict.

Select the single affected `server_verification` Operator case with local
receivers. Keep ordinary coverage. Reuse the schedule case unless changed.
014 owns the Python example once. No live notification credentials.
