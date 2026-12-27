---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-005, REQ-010, REQ-013, REQ-015]
depends_on: [TASK-002, TASK-004]
---

# Select and activate one cumulative group snapshot

Join 002's admission handoff to 004's source reads in scheduler and
[GroupPoller](../../../../crates/wyrd/wyrd-server-verification/src/groups.rs#L145-L248).
The real group trigger needs both. Follow the [consumer design](../design/notes.md#activation-and-acceptance)
and [focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).

## Acceptance

1. **REQ-001, REQ-005, REQ-013, REQ-015.** Drive a due group through
   pg_verification_groups under the scheduling lock. Interrupt before
   input ACK and commit. Verify rollback preserves pending generation,
   activation consumes only the selected generation, concurrent activity
   survives and lost-response retry creates no second execution.
2. **REQ-003, REQ-010, REQ-013, REQ-015.** At source selection vary visibility
   and scheduling ACK around the exclusive cutoff. Check repeated slots,
   ordered IDs, missing values, staged inputs later refused, first ingest,
   duplicate collapse, result-ID ties and later cumulative inclusion.
   Private candidates never schedule activity. Verify qualifying input
   and summary ACKs do. Capture source query cost.
3. **REQ-013.** Hold selected detail incomplete at and beyond five minutes
   by PostgreSQL time. Require pending then one atomic snapshot-incomplete
   refusal without authority, evaluation or dispatch.
