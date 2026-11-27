# wyrd-ui-refresh orchestration status

Snapshot: 2026-11-27, change branch `change/wyrd-ui-refresh` at ca8ea8fcf.
Maintainer rulings live at the end of `implementation-plan.md`; this file only
tracks execution state.

## Current state

verification-workflow-ui merged (`5c678f69a`); UNOWNED passed r5 and merged
(`ae8887d72`). PR-REVIEWS is in mid-task remediation M1 (11 findings,
`review/uiperf-pr-reviews-m1/` in its worktree). VERIFY and PRINCIPALS are
stopped pending the maintainer. TASK-002 merged the change branch and is in
UIPERF review r1.

## TASK-010 Gateway cache remediation (merged)

- r1 FIX_REQUIRED (4 findings), r2 FIX_REQUIRED (one proof gap), r3 PASS.
- The six pre-existing broad `wyrd-testing --test gateway` failures went to
  TASK-005 (answered vs refused capture rows, peer timing fixture) and the
  managed Vault lane.
- The wait audit cites spec revision 5 REQ-018 and the maintainer rulings as
  the approved basis for its read-through waits.

## Tasks

| Task | Worktree / branch head | State | Next |
|---|---|---|---|
| 004, 006, 007, 009 | merged | PASS | none |
| 001 Core pages | `wyrd-ui-refresh-TASK-001` b48a122d2 | Review r1 FIX_REQUIRED (FIND-TASK-001-18..22) | waits on VERIFY for FIND-20 (`verifier_ref`) |
| 002 Observe | `wyrd-ui-refresh-TASK-002` 15aa522e8 (merged change branch) | UIPERF review r1 running | merge on PASS |
| 003 Saved analytics | merged | PASS | none |
| 005 Gateway | merged | PASS | none |
| 008 RUM | merged `26db70f9b` | UIPERF r3 PASS | none |
| 010 Gateway cache | merged `7d156e9c4` | r3 PASS | none |
| PR-REVIEWS (UNOWNED 5, 11; `bifrost.github.pull_request_reviews`) | `wyrd-ui-refresh-UIPERF-PR-REVIEWS` | Mid-task M1 remediation: FIND-1,2,4-7,9-11 closed; FIND-3 sort boundary, FIND-8 handoff-acknowledged column, three oracle-lane failures in progress | Codex review, then merge |
| UNOWNED (`cards.lookup`, `cards.repositories`, `cards.related`) | merged `ae8887d72` | r5 PASS | none |
| VERIFY (UNOWNED 3, 4, 12, `verifier_ref`) | `wyrd-ui-refresh-UIPERF-VERIFY` 05c931ca3 | Stopped by maintainer | revert review-set hunks (superseded by PR-REVIEWS); keep Verify-page work; resume only when told |
| PRINCIPALS (UNOWNED 8, 9, 13, 14) | `wyrd-ui-refresh-UIPERF-PRINCIPALS` f66167adf | Stopped by maintainer | Roles GROUP BY, settings-page measurements and caller pins; resume only when told |

## Process

- **Per task:** one worktree per implementer. Before review, the orchestrator
  checks the closure table: one row per packet or audit item with test,
  assertion, selector and result, and each assertion must observe what its row
  claims.
- **Review:**
  - Detached worktree `review-uiperf-<N>-r<k>`; a checks log (lints,
    `ui:check`, `codegen:check`) ending with `exit N`.
  - `codex exec -m gpt-6.1-sol -c model_reasoning_effort="medium"` running
    `$wyrd-task-review`, with records under `review/uiperf-<N>-r<k>/`.
  - Commit the records on the change branch; merge `--no-ff` on PASS.
- **Repeated FIX_REQUIRED on the same issue** means a root cause the packet is
  missing.
- Each task reports before/after HTTP requests, SQL/Bifrost statements,
  sequential waves and median latency.

## Closeout (after all merges)

1. cargo check, lints, `ui:check`, `codegen:check`, browser journeys, one
   `mise run gate`.
2. Codex SQL diagnosticians on three axes: optimized queries, reuse of Bifrost
   conventions and built-in columns, correct data in the UI. Include the check
   that a call made before a price change keeps its original cost and version.
3. Final report. Do not run `$wyrd-change-review`.

## Shared SYSTEM lookup

Every Bifrost system read (verification inspection, RUM, usage, storage
inventory, query profiles, scheduler, runner) calls `system_principal_id`, a
PostgreSQL SELECT, before `SystemReadAuthority::resolve`. A warm read
therefore issues a statement that is neither a cache miss nor a permission
check (preference #29). The fix is made once at the owner, by UIPERF-VERIFY:
`SystemReadAuthority::resolve` takes the SYSTEM identity from the existing
authority cache and its callers drop their own lookup. RUM's
`application_page` read is a bounded, paged UI listing of PostgreSQL metadata,
not a hot path, so the cache rule does not apply to it.

## Open maintainer items

- REQ-005 wording versus entry spans needs a spec owner update.
- Bifrost list-column WHERE pushdown bug.
- Flaky "development environment lifecycle" test, for the closeout gate.
