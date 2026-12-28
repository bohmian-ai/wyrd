---
id: TASK-012
kind: implementation
status: review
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

   **Evidence.** The case now runs on its own selected deployment. A cold
   document reads the session exactly once. Opening Verify inside that document
   then holds every read until all have arrived: search and summary with facets
   closed, plus one values request naming both fields with Status and Verdict
   open. It fails on any other product request, a second values request, a read
   that waits for another, or a warm session read. Paging, sorting, regrouping
   and opening an uncached facet must each cost exactly one named request, and
   closing or reopening a cached facet none. The extra request the page issues
   itself must still be counted. The restricted reader holds 011's summary
   grant over one Prompt and still sees three of five executions. No server
   read changed, so 007's statement ceilings were reused.
2. **REQ-011, 012.** On a stable population with running work and a hidden
   sibling, open the running filter in Query before progress is visible.
   Execute as the same caller. Compare exact expected IDs once each across
   Verify and SQL. Edit and rerun against a known different result.
   Download a real CSV and compare headers and parsed cells to that run.
   Hidden rows and private fields stay absent. Reuse the server test for
   late older versions and 011 for peer denials.

   **Evidence.** `Verify carries one authorized selection through Query to CSV`
   signs in a User created with `viewer` on one Service and bound to the summary
   by `ExecutionGrants`. Beside its three running and three ended executions, a
   sibling Service has one of each. An administrator's SQL first shows all eight
   lifecycles and history for the ended four alone, so the running ones have no
   progress to show. Verify, the Query answer and the Query table must each hold
   the three running IDs once, in order. The statement is then edited to
   `SELECT *` over the other statuses with its original binds, and must return
   the three ended IDs with their known status, verdict and result. The
   downloaded file's heading and every parsed cell must equal that answer. It
   fails if a withheld ID, Service name or Card UID appears in either page,
   either answer or the file, or if the file names `input_digest`,
   `accepted_revision` or `accepted_digest`.

Use one filtered `mise run test:board:ui` invocation via
`WYRD_UI_BOARD_FILTER`. Keep [the Board case registry](../../../../crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs#L156)
and Vitest selection aligned. Confirm both observations executed against
the selected store with the embedded SPA. Use the existing
[BoardReviews deployment pattern](../../../../crates/wyrd/wyrd-testing/tests/server_platform/identity_ui_e2e.rs#L3154-L3184)
to start a separate selected deployment for these observations. Leave
the shared ordinary Board server intact. No SDK or general browser sweep.

## Execution record

Tested tree: the commit that adds this section, on `5959d0f235`. Only test
code changed. The page already sent one values request for both facets.

| Command | Result |
|---|---|
| `WYRD_UI_BOARD_FILTER='^Verify (budgets independent support and probe sensitivity\|carries one authorized selection through Query to CSV)$' mise run test:board:ui` | 2 passed, 57 not selected |
| `mise exec -- cargo clippy --locked -p wyrd-testing --test server_platform -- -D warnings` | passed |
| `mise run fmt:check`, UI `pnpm run check`, `mise exec -- git diff --check` | passed |

`BoardVerify` refuses to start unless its server selects progress. The launcher
checks the embedded SPA at that server's origin. Both cases read only that
server, and the second also reads both published sources by name. The shared
ordinary Board server is unchanged.

Limits:

- `PublishedLifecycle` stages the second case's executions through the
  production row builder and outbox. No worker ran them and the queue holds no
  row for them. This keeps the population still and guarantees that running
  work has no history. The budget case's executions are real direct ones.
- Oracle warns that revision 0 is not visible for each of the four running
  executions when the administrator's check reads history. That is the state
  the check requires.
- The budget case no longer runs on the ordinary store. Other cases there still
  cover Verify's rows, summary, facets and restricted readers.
- Neither case was run against a deliberately broken page. What each assertion
  would catch is reasoned from the code, not observed.
