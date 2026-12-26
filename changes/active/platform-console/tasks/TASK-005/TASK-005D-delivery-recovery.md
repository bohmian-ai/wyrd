---
id: TASK-005D
kind: implementation
status: superseded
spec: SPEC-platform-console
spec_revision: 6
requirements: [WF-2, ADM-1, STORE-1, AC-4, AC-5, DATA-1, READ-1, READ-2, READ-3, PERF-2, AC-P]
depends_on: [TASK-005C]
---

# Recover a partial delivery and inspect authorized history

Follow 005B’s scheduled execution through 005A’s frozen dispatches and
005C’s live destination operations. Keep retries in `OperatorWorker::{attempt,resolve}`
in `crates/wyrd/wyrd-server-verification/src/operators.rs`. The
[delivery contract](../../../../../architecture/wyrd-design.md#delivery)
governs eligibility and receipts. No new notification UI or release gate.

## Acceptance

1. **Recover one failed sibling (WF-2, STORE-1, AC-4).** Trigger an eligible
   failed verdict. Observe a successful webhook and a Slack 503. Edit the
   saved target and template via 005C’s update operation, then rotate the
   credential and retry on another replica. Compare the provider receipts
   with the original dispatch IDs. Require one webhook receipt and one Slack
   retry returning success with the original channel and rendered text,
   original provenance and current token. Use an inherited template for this
   case. Trigger a fresh eligible execution after the edit. Its new dispatch
   must reach the edited target with the new default text. Compare receipts
   by dispatch ID so an implementation that ignores all edits fails.
2. **Respect current authority (WF-2, ADM-1, AC-4/5).** Between attempts,
   revoke authority, disable the destination or its connection, or invalidate
   compatibility or origin. Each must prevent provider contact. Preserve transient key-outage
   handling and PagerDuty deduplication for eligible ambiguous retries.
   Distinguish those from 005C’s unknown test send, which never auto-retries.
   Keep only eligible failed dispatches retryable. Preserve independent results.
3. **Inspect outcomes (WF-2, DATA-1, READ-1–3, PERF-2, AC-P, AC-5).** As
   authorized and restricted readers, compare retained Bifrost outcomes to
   receipts after delivery. Use 005C’s visible page, batch latest outcomes
   once, page history by cursor and fetch detail only on selection. Apply
   scope before paging. Denied references, sibling correlation and provenance
   stay hidden. Exclude credentials and raw provider bodies from responses
   and logs. Keep audit separate. Require one Bifrost statement per outcome
   batch, page or selected detail, no per-row work and no metadata fallback.
   Follow [measurement rules](../../acceptance.md#proof-applied-to-each-task-entry).

Extend `server_verification/pg_operator_delivery`, especially
`next_attempt_on_another_replica_uses_the_rotated_credential`. Reuse its
fan-out, revocation and PagerDuty cases and affected `server_registry/pg_github_delivery`
checks for check, comment, selected final output and reads after cleanup
([X selectors](../../acceptance.md#command-key)). Hand exact bindings and
versions to 006 and the same tested operations, history and provider fixture
to 007. This connected journey closes 005.
