---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-verification-retirement
spec_revision: 1
requirements: [REQ-008, REQ-011, REQ-012]
depends_on: [TASK-001]
---

# Inspect and cancel settled work after the queue forgets it

Follow the [design](../design/notes.md) and [shared proof](TASK-001-independent-delivery.md#shared-proof).
001 permits removal without losing dispatches. [Inspection](../../../../crates/wyrd/wyrd-server-verification/src/control/service/inspection.rs#L1484)
still requires a queue row on repeat cancellation. Extend the
[published reader](../../../../crates/wyrd/wyrd-server-verification/src/published.rs)
and existing consumers only where current behavior fails. Use proven
Stage 3 publications and controlled removal. 005 owns GitHub-specific
comparisons. 008 proves the production sweep.

## Architecture

Inspection uses the live queue selection while present and the matching
published terminal version after removal. Remove the mandatory queue lookup
for settled cancellation and receipt replay. Keep the live cancellation
fence, exact run permission, audit, independent delivery status and
current access checks. Bifrost holds approval decisions, history and exact
File associations. No replacement archive or broader SYSTEM access.

## Acceptance

1. **REQ-011.** **Unit.** Reuse the [published reader cases](../../../../crates/wyrd/wyrd-server-verification/src/published.rs#L755)
   for incomplete history and unknown parents. Cover any new pure
   classification gap there. A direct execution, mismatched version or
   unproven parent cannot establish a queued terminal disposition.
   Do not create a server fixture for each invalid record.
2. **REQ-011, REQ-012.** **Inspection journey.** Reuse [live versus
   published visibility](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/visibility.rs#L232)
   and extend [retained detail](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_routes.rs#L3593)
   for repeat cancellation after controlled removal and restart. Require
   the same settled status under audited run permission, no new step or
   dispatch, and denial for read-only or foreign callers. A direct call
   cannot become cancellable. Capture the retired lookup including the live
   miss and published detail without queue access. Only 008 races the
   production sweep.
3. **REQ-008, REQ-011.** **Approval journey.** Reuse [pending signoff](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_approvals.rs#L582)
   for restart, wakeup, conflicting decisions and denial. Extend the
   existing [approval replay](../../../../crates/wyrd/wyrd-server-verification/src/control/service/approvals.rs)
   after settlement and removal. Require the same receipt and occurrence,
   result and execution count. This catches replay that wrongly depends
   on a live job. Check dispatch status in the existing delivery journey.
4. **REQ-011, REQ-012.** **Inspection and evidence reuse.** Trace the
   [Stage 3 readers](https://github.com/bohmian-ai/wyrd/blob/5430a299bca0e1d8b7469d4f79680934cdcab6c1/changes/active/verification-storage/spec.md#readers-and-downstream-work)
   for status, invocation and publication pages, feedback, reports,
   discovery, exact File downloads and managed SQL. Credit existing proof
   only where the absent-row path is covered or independent of queue
   presence. For any changed authorization or storage boundary, extend
   its existing negative and positive cases. Use Oracle integration for
   filtering before expressions and separate grants. Use existing caller
   journeys for surviving grants after Card deletion and denial of revoked,
   foreign, unprovable and same-digest substitute access. Do not rerun
   unrelated reader suites or repeat the full matrix at activation.
