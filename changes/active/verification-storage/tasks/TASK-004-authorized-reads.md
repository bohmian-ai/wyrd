---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-004, REQ-007, REQ-010, REQ-011, REQ-012, REQ-015]
depends_on: [TASK-003]
---

# Record direct outcomes and authorize both execution modes

Use the existing Scribe outbox at control/service/direct to write 001's
layout. Read those records alongside 003's lifecycle versions in the
[two read paths](../design/notes.md#which-record-answers-each-question).
Keep Vala's reader and Oracle's managed-source enforcement. Follow
[focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).
Leave distributed and full caller journeys to 008.

## Local verification for recording and access

Use reservation and outbox tests for capacity, loss and release. Select
only the held-delivery case in pg_direct_execution for the real response
boundary. At the dedicated reader and Oracle source, use controlled records
and focused permission, visibility and query-cost cases. Reuse existing
authority, File and audit proof where unchanged. Do not boot a separate
server for every grant combination. Peer execution, complete caller
journeys and direct versus queued parity belong to 008.

For local handoff, stop when the changed assertions and acceptance
entries have focused evidence and required checks pass. Use exact test
filters, combining related cases once. No `all()`, unfiltered journey
targets or family sweeps for routine task proof. If a mandatory gate or
a specific uncovered regression requires more, name it and use the
narrowest covering check. Reuse valid results on repair and review.
Keep cross-surface integration in 008.

## Acceptance

1. **REQ-001, REQ-004, REQ-015.** At the reservation boundary exhaust item
   and byte capacity separately. Include room for exactly one item when
   two are required. Observe immediate refusal before effects
   without partial staging. In the focused pg_direct_execution case hold
   delivery with capacity available. Verify response without persistence
   wait, lease, checkpoint or recovery reads.
2. **REQ-003–004.** Inspect actual writes for one logical input, outcome
   and narrow summary with matching identity and bucket. Inject delivery
   failure and check counted loss and reservation transfer or release
   through success, error and cancellation. Compare modes in 008.
3. **REQ-001, REQ-007, REQ-010–012, REQ-015.** At control/service, inputs
   and results, pause admission and terminal publication independently.
   Verify live status and dedicated detail follow the queue under scoped
   SYSTEM access. Check sibling, incomplete and conflicting records,
   sensitive data, unknown parent, surviving grant after Card deletion,
   revoked access, tenant isolation and exact private File identity.
4. **REQ-003, REQ-011, REQ-015.** At Oracle's source boundary exercise
   disjoint input, event, output and summary grants. Direct records follow
   delivery. Queued input requires published activation, progress validated
   terminal selection and detail a winning result. Check output-only access,
   denied physical access and filtering before expressions, joins, counts
   and paging. Preserve separate evidence and approval permissions and
   audit. Pin live and published costs. Prepare the grant reference.
