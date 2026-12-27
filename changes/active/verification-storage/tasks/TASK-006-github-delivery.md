---
id: TASK-006
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-005, REQ-009, REQ-011, REQ-014, REQ-015]
depends_on: [TASK-002, TASK-004]
---

# Resume only missing GitHub delivery

Use 002's reservations and 004's authorized report reads at github_delivery
under the [consumer design](../design/notes.md#activation-and-acceptance).
Use [focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence)
at recorded and deliver. Keep the complete signoff journey in 008.

## Acceptance

1. **REQ-001, REQ-009, REQ-014–015.** Withhold one outcome, observe pending,
   restart delivery and count only the missing send. Re-park and verify
   the first recorded outcome, safe metadata and original report reference
   survive without reacquiring extraction or advancing graph history.
2. **REQ-005, REQ-011, REQ-014.** Change generation with access intact.
   Separately revoke access while keeping generation unchanged.
   Count no unauthorized sends. Verify distinct normal and cancellation
   identities at the same pair and reservation identity without input.
