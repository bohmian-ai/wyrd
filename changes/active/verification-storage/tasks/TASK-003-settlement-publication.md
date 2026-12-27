---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-008, REQ-009, REQ-010, REQ-015]
depends_on: [TASK-001]
---

# Publish the disposition that wins settlement

Use 001's real claim and terminal history to close the [settlement gap](../design/notes.md#one-execution-through-storage).
Extend Vala's existing claim and publication decisions through runner,
the SQL queue and Scribe outbox. Keep the candidate isolated under
[shared checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).
Use 001's submitted origin for races. 005 covers groups and 006 covers GitHub delivery.

## Acceptance

1. **REQ-008–009.** Extend pg_claim_delivery's held settlement and
   pg_operator_delivery races with focused queue cases only.
   Stall persistence at graph exit. Observe
   compute available to another execution with renewal and claim slot
   retained. Race takeover, cancellation and principal revocation against
   success during Scribe outage. Check prompt SQL disposition, notification,
   frozen pair, eventual drain and zero losing Operator dispatch. Drop a
   successful settlement reply and verify one logical disposition and
   stable dispatch identity under single and batched completion.
2. **REQ-003, REQ-009–010.** Capture committed state and actual executions
   rows from admission through terminal publication. Roll back a transition.
   Only committed admission and status changes increment and mark pending.
   Verify permitted coalescing, no progress or renewal summaries, trusted
   correlations, original sanitized failures and winning-only result fields.
   Compare full terminal detail including null versus omission without a
   second result retry. Keep the existing hosted path working separately.
3. **REQ-001, REQ-010, REQ-015.** Lose the terminal ACK and restart the publisher.
   Hold the terminal retry ACK. Deliver the older admission ACK while
   terminal publication is pending and prove it stays pending. Release
   the matching ACK and check the clear after drain. Count zero graph retries.
   Replay out of order
   and check one highest version resolving to the exact private chain.
   Reject conflicting terminal identities. Exercise multiple pending pages,
   indexed tenant separation and no publication locks across
   storage IO. Check the
   [agreed background grouping](../../../inactive/verification-engine/spec.md#ve-20--read-and-wait-budgets)
   of publication clears. 001 covers grouped selection.
   Retain settled rows.
