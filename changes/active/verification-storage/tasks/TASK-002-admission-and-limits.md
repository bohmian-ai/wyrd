---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-015]
depends_on: [TASK-001]
---

# Admit every queued origin within enforceable hosted limits

Extend 001's isolated submission through [all admission owners](../design/notes.md#one-execution-through-storage).
control/service, scheduler and github_pull_requests feed runtime and
submissions. ExecutionBinding lacks effect maxima and TenantEvidence
currently charges all consumed sources to every attempt. Use the existing
Vala account and shared governor. Follow [shared checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).
Leave publication to 003 and group source selection to 005.

## Acceptance

1. **REQ-001, REQ-003, REQ-005, REQ-015.** Drive keyed submit, schedule,
   group and PR through their actual admission triggers. Interrupt before
   full ACK, before commit and after commit. Check pg_queued_admission,
   pg_verification_groups and server_registry pg_pull_request_reservations
   against real rows. Only activated work runs. Preserve reservation pins,
   source windows, accepted authority and immutable bucket across midnight.
   Retry the same key and conflict on changed content. Check schedule cursor,
   concurrent group generation and PR webhook response and redelivery.
   Cancel, refuse and supersede before activation. Late receipts cannot
   invent a pointer, authority, verdict, dispatch or runnable work.
2. **REQ-006.** At the action and check boundaries exercise concurrent
   producers with distinct and shared sources. Verify first-consumer
   attribution, enforced maxima and independent fit. Use actual encoded
   bytes and fact counts at both limits including closure. Refuse impossible
   admission, stop before an unreservable effect and select the bounded
   exhaustion failure. Temporary contention defers without spending.
   Reuse replay's plan arithmetic. Measure held and released charges through
   cancellation and drain, including a fixed-budget recovery scanning over
   32 MiB of duplicates and abandoned frames. The in-limit chain still runs.
3. **REQ-007–009, REQ-015.** Extend pg_hosted_compaction, pg_hosted_artifacts,
   pg_deferred_evidence and file_identity at the changed boundary. Reclaim
   after tool publication, compaction and approval arrival during park.
   Verify required selection before retry, release or park, exact receipts,
   no same-digest File substitution and no missed wake. Exercise accepted
   ceilings, missing SYSTEM and lost live source access. Count prohibited
   calls and check denial audit. No authority substitution or false judgment.
