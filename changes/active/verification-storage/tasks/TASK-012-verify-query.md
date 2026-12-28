---
id: TASK-012
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 2
requirements: [REQ-001, REQ-011, REQ-012, REQ-015]
depends_on: [TASK-011]
---

# Carry the scoped Verify selection through Query and CSV

007 proved SQL agreement without a browser. Use 011's scoped summary
grant and one authorized parent to complete [the browser path](../design/notes.md#4-carry-the-same-selection-from-verify-to-downloaded-csv).
Keep query construction at VerifySql and authorization at Oracle. Use
[shared proof](TASK-001-hosted-restart.md#shared-proof).

## Acceptance

1. **REQ-001, 012, 015.** Extend [Verify budgets independent support and probe sensitivity](../../../../crates/wyrd/wyrd-server/wyrd-ui/tests/board.integration.test.ts#L2880).
   With Status and Verdict explicitly open, hold real browser traffic
   and verify search, summary and one values request for both fields
   overlap. Closed facets need only search and summary. No warm session
   read and at most one earlier cold session request. Keep one request
   for paging, sorting, regrouping and uncached opening, none for closing
   or cached reopening. Reuse 007's matching five/three statement ceilings
   and one-statement interactions unless affected.
2. **REQ-011, 012.** On a stable population with running work and a hidden
   sibling, open the running filter in Query before progress is visible.
   Execute as the same caller. Compare exact expected IDs once each across
   Verify and SQL. Edit and rerun against a known different result.
   Download a real CSV and compare headers and parsed cells to that run.
   Hidden rows and private fields stay absent. Reuse the server test for
   late older versions and 011 for peer denials.

Use one filtered `mise run test:board:ui` invocation via
`WYRD_UI_BOARD_FILTER`. Keep [the Board case registry](../../../../crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs#L156)
and Vitest selection aligned. Confirm both observations executed against
the selected store with the embedded SPA. Use the existing
[BoardReviews deployment pattern](../../../../crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs#L3154-L3184)
to start a separate selected deployment for these observations. Leave
the shared ordinary Board server intact. No SDK or general browser sweep.
