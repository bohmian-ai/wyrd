# wyrd-ui-refresh orchestration status

Snapshot: 2026-11-26, change branch `change/wyrd-ui-refresh` at 16455ff1c.
Maintainer rulings live at the end of `implementation-plan.md`; this file only
tracks execution state.

## Current state

TASK-010 passed review r3 and merged (`7d156e9c4`). The hold is lifted. Every
paused task has a new implementer, which first commits the previous WIP and
merges the change branch; the common brief is in the orchestrator scratchpad
(`resume-rules.md`). TASK-002 waits for UNOWNED to merge.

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
| 001 Core pages | `wyrd-ui-refresh-TASK-001` f87aa4696 | Resumed (new implementer) | StatementCapture for UIPERF-001-6, 21 real component Cards for live paging, Python/TS/CLI parity for order, latest and total, codegen and journey reruns, UNOWNED-6 |
| 002 Observe | `wyrd-ui-refresh-TASK-002` bf04f2c1d, clean | Candidate reads Card descriptions with one `cards.lookup` | Review after UNOWNED merges (it needs `cards.lookup`) |
| 003 Saved analytics | `wyrd-ui-refresh-TASK-003` 47d679695, 148 files uncommitted | Resumed (new implementer) | stored generated `scope_key` column plus `(tenant, scope_key)` index with an EXPLAIN-under-RLS test; merge the change branch; StatementCapture. Then review |
| 005 Gateway | `wyrd-ui-refresh-TASK-005` e0f79333c, 4 files uncommitted | Resumed (new implementer), plus the broad gateway failure fixes | price-version immutability (insert-only, a conflicting re-send refused with a stable WyrdError, retire sets only `active`, `active` removed from entry JSON, a test that pre-existing rows are unchanged, `wyrd-design.md` update), a "More" control past 200, no refresh after save |
| 008 RUM | `wyrd-ui-refresh-TASK-008` 476fb34d7, 5 files uncommitted | Resumed (new implementer) | StatementCapture pins (one source-map SELECT per error request, one SYSTEM lookup), an application selector past 100 apps. Then review |
| UNOWNED (`cards.lookup`, `cards.repositories`) | `wyrd-ui-refresh-UIPERF-UNOWNED` a749d7b57 | Review r1 FIX_REQUIRED (records committed `c76e32a83`); remediation resumed | Merges before TASK-002 |
| VERIFY (UNOWNED 3, 4, 5, 12, label wave) | `wyrd-ui-refresh-UIPERF-VERIFY` 792b9043e, 13 files uncommitted | Resumed (new implementer) | Review |
| PRINCIPALS (UNOWNED 8, 9, 13, 14) | `wyrd-ui-refresh-UIPERF-PRINCIPALS` 4c3c34bde, 49 files uncommitted | Resumed (new implementer) | Review |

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

## Open maintainer items

- REQ-005 wording versus entry spans needs a spec owner update.
- Bifrost list-column WHERE pushdown bug.
- Flaky "development environment lifecycle" test, for the closeout gate.
