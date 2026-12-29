---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-verification-retirement
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-004, REQ-005, REQ-006, REQ-009, REQ-012]
depends_on: [TASK-002]
---

# Recognize an earlier selection and deliver the next verdict change

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
Use 002's binding and job operations at the [group scheduler](../../../../crates/wyrd/wyrd-server-verification/src/groups.rs).
The pending row disappears on consumption. Today the [previous verdict](../../../../crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs#L385)
disappears with the job. Keep these decisions at the group owner.
Use existing eligible sources locally. 003 owns keyed source confirmation.
007 joins those paths.

## Architecture

The group producer owns selection identity and the previous verdict.
Replace the completed-job lookup with the approved selection mapping and
one current verdict and result per binding and group. The pending row only
schedules activity. Bifrost retains the actual inputs and results. Use 002's
common enqueue and 001's winner decision. Save verdict and resulting
dispatches atomically, keeping evaluation concurrent and delivery external.
Preserve existing cutoff rules and newer pending activity.

## Acceptance

1. **REQ-001, REQ-002, REQ-004–006, REQ-009, REQ-012.** **PostgreSQL
   integration.** Add the prospective mapping and partial unique baseline
   index. Extend [selection identity and ordering](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L3122)
   and [pending generation](../../../../crates/wyrd/wyrd-sql/tests/integration/pg_verifier_executions.rs#L4032)
   only for changed decisions. Rollback consumes nothing. Commit only
   the selected generation with the binding update and job. After removal,
   identical content returns the original ID in one lookup without
   consuming newer activity or changing the latest binding. Different
   content can proceed. Checking only the pending row misses duplicates.
2. **REQ-002, REQ-006, REQ-009.** **Same SQL fixture.** Settle overlapping
   snapshots out of admission order, including ties in one batch. Remove
   the previous winner before the next comparison. Follow existing batch
   order. Verify the first and unchanged verdicts send nothing, then
   change through inconclusive. Compare exact execution, previous result,
   previous verdict and one dispatch ID per frozen Operator. Confirm
   only a new winner changes the baseline or dispatches on single and
   [batched completion](../../../../crates/wyrd/wyrd-server-verification/src/group_commit.rs).
   Include rollback, replay and stale attempts for those effects only.
   Reuse 001's lease and actual send checks.
3. **REQ-004, REQ-006, REQ-012.** **Group journey.** Extend [interrupted selection](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups/selected.rs#L714)
   at the scheduler-to-history boundary. Lose the successful reply,
   remove the published job, restart and reselect the same Bifrost
   content. Verify the same execution and preservation of newer activity.
   This catches a different digest on reconstruction. Reuse [cutoff and cost](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_groups/selected.rs#L835)
   for cumulative inputs, repeated slots, late summaries, incomplete
   snapshots, expiry and one source query. Credit 003's capture when
   equivalent. No additional cutoff or notification matrix.
