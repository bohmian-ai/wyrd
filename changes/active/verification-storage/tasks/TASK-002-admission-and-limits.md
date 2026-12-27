---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-005, REQ-006, REQ-015]
depends_on: [TASK-001]
---

# Admit queued work within enforceable hosted limits

Extend 001's submit_history handoff through control/service, submissions,
scheduler and github_pull_requests under the [admission design](../design/notes.md#one-execution-through-storage).
Use [focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).
Generalize 001's bounded graph at ExecutionBinding and TenantEvidence.
Reuse Vala's account, shared governor and existing plan arithmetic tests.
005 owns the group trigger and generation transaction.

## Acceptance

1. **REQ-001, REQ-003, REQ-005, REQ-015.** Extend the lost-response case
   in pg_queued_admission. Interrupt staging, commit and response separately.
   Only committed activation earns 202. Same-key retry across midnight
   preserves ID, bucket, authority and progress. Changed content conflicts.
2. **REQ-005.** At the schedule transaction check rollback preserves the
   cursor and commit consumes the pinned window once. At the PR reservation
   boundary use pg_pull_request_reservations via
   `mise run dev:journey -- server_registry '<filter>'`. Race late input ACK against
   refusal, cancellation and supersession. No fabricated root, authority,
   runnable work or dispatch. Leave webhook redelivery to integration.
3. **REQ-001, REQ-006.** At action_bound, check_bound and consumed_by run
   concurrent producers sharing one source and reading distinct others.
   Verify first-consumer attribution and independent fit. Exercise byte
   and fact limits including framing and reserved closure. Count no effect
   without room, reject impossible admission and distinguish bounded
   permanent failure from temporary deferral.
4. **REQ-006, REQ-015.** Feed the hosted reader an in-limit selected chain
   with over 32 MiB of physical duplicate and losing frames. Keep the
   governor budget fixed. Assert completion without retaining the scan,
   charged copies and directories within budget and release only when
   outstanding work drains, including cancellation.
