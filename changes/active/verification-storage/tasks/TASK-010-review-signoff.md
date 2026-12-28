---
id: TASK-010
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-005, REQ-007, REQ-009, REQ-011, REQ-012, REQ-014, REQ-015]
depends_on: [TASK-006, TASK-007, TASK-007-remediation]
---

# Resume signoff and open the review that admitted each member

002 fenced reservations and 006 proved missing-only GitHub delivery.
Complete [the review journey](../design/notes.md#2-keep-a-review-tied-to-its-admitting-generation)
through webhook, approval, retry and inspection. Keep frozen membership
at the PR owner and delivery outside graph progress. Use [shared proof](TASK-001-hosted-restart.md#shared-proof).

## Acceptance

1. **REQ-001, 005, 007, 009, 012.** Exercise
   [the pending approval case](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_approvals.rs#L286)
   on the selected server. Open PR 1 at H1, publish green CI, restart
   while signoff is pending, approve and retry. Compare the same execution,
   occurrence, durable receipt and passing result. Keep denied, foreign
   and conflicting decisions ineffective. No second judgment.
2. **REQ-005, 009, 014.** Redeliver the webhook after interruption. Reuse
   [006](TASK-006-github-delivery.md) for extraction, access and generation
   checks, missing-only delivery and distinct cancellation identity.
   Check one frozen generation and unchanged progress through the real
   handoff. A delayed ACK cannot activate a cancelled or refused member.
   Select only the affected reservation or delivery cases if invalidated.
3. **REQ-011, 012, 014, 015.** Use [BoardReviews](../../../../crates/wyrd/wyrd-testing/tests/server_platform/board_reviews.rs)
   on the selected installation. Keep two generations of one head. From
   Verify and execution detail open the admitting generation for cancelled
   and queued members, then open a refused member beyond page one.
   Require the original generation, exact member and existing page/read
   budget. Use the authorized frozen review association even without input.
   No invented history, refusal in discovery, or disclosure to a reader
   outside the Repository. Preserve the existing denial case.

Select the signoff case in `server_verification`. For item 3 use
`WYRD_UI_BOARD_FILTER` with `mise run test:board:ui` for
`Reviews open from Verify and an execution at the admitting set` and
`Reviews deny a Repository outside the reader's scope`. Check both ran.
Give these cases a separate selected `BoardReviews` deployment through
the existing Board harness. Leave the shared ordinary server for the
other review and account cases.
