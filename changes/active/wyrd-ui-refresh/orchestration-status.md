# wyrd-ui-refresh orchestration status

Snapshot: 2026-11-26, change branch `change/wyrd-ui-refresh` at 16455ff1c.
Maintainer rulings live at the end of `implementation-plan.md`; this file only
tracks execution state.

## Current hold

Every task is paused until TASK-010 (Gateway cache and storage remediation)
is implemented, reviewed and merged. Then the other tasks resume in the order
below.

## TASK-010 Gateway cache remediation

- Source: `review/gateway-diagnosis/r2-report.md` (accepted; `r1-report.md` was
  rejected because it refused requests on a cache miss).
- Scope: N3, N4, N5, F4, F2, N1a-c, N2, F5, F7 projection. F6 stays with
  TASK-005.
- Steps:
  1. Codex wrote `tasks/TASK-010-gateway-cache-remediation.md`, decision
     complete. Done.
  2. A Claude implementer in its own worktree implements it.
  3. A Codex `$wyrd-task-review`; FIX_REQUIRED goes back to the implementer;
     merge `--no-ff` on PASS.
- State: candidate 6acec0c9e reviewed r1 FIX_REQUIRED (4 findings: superseded
  cold fills, incomplete Flights protocol, cancelled spend publication, missing
  whole-request zero-SQL and eviction proof). Remediation
  `review/TASK-010-r1/TASK-010-R1-cache-fill-and-spend-publication.md` sent back
  to the implementer. The 6 broad `wyrd-testing --test gateway` failures are
  pre-existing; owners: TASK-005 capture proof (answered vs refused rows, peer
  timing fixture) and the managed Vault lifecycle.
- Constraint: all Gateway metadata caching reuses or extends `GatewaySnapshots`.

## Tasks

| Task | Worktree / branch head | State | Next |
|---|---|---|---|
| 004, 006, 007, 009 | merged | PASS | none |
| 001 Core pages | `wyrd-ui-refresh-TASK-001` f87aa4696, 15 files uncommitted | Sent back; implementer stopped at session restart | Resume: StatementCapture for UIPERF-001-6, 21 real component Cards for live paging, Python/TS/CLI parity for order, latest and total, codegen and journey reruns, UNOWNED-6 |
| 002 Observe | `wyrd-ui-refresh-TASK-002` bf04f2c1d, clean | Candidate reads Card descriptions with one `cards.lookup` | Review after UNOWNED merges (it needs `cards.lookup`) |
| 003 Saved analytics | `wyrd-ui-refresh-TASK-003` 47d679695, 148 files uncommitted | Implementer stopped | Resume: stored generated `scope_key` column plus `(tenant, scope_key)` index with an EXPLAIN-under-RLS test; merge the change branch; StatementCapture. Then review |
| 005 Gateway | `wyrd-ui-refresh-TASK-005` e0f79333c, 4 files uncommitted | Implementer stopped | Resume after TASK-010: price-version immutability (insert-only, a conflicting re-send refused with a stable WyrdError, retire sets only `active`, `active` removed from entry JSON, a test that pre-existing rows are unchanged, `wyrd-design.md` update), a "More" control past 200, no refresh after save |
| 008 RUM | `wyrd-ui-refresh-TASK-008` 476fb34d7, 5 files uncommitted | Implementer stopped | Resume: StatementCapture pins (one source-map SELECT per error request, one SYSTEM lookup), an application selector past 100 apps. Then review |
| UNOWNED (`cards.lookup`, `cards.repositories`) | `wyrd-ui-refresh-UIPERF-UNOWNED` a749d7b57 | Review r1 FIX_REQUIRED, 5 findings: relation paging, Verifier labels, inbound visibility, latency evidence, MCP negative tests | Copy records from `review-uiperf-unowned-r1` into `review/uiperf-unowned-r1/`, commit, send back. Merges before TASK-002 |
| VERIFY (UNOWNED 3, 4, 5, 12, label wave) | `wyrd-ui-refresh-UIPERF-VERIFY` 792b9043e, 13 files uncommitted | Implementer stopped | Resume |
| PRINCIPALS (UNOWNED 8, 9, 13, 14) | `wyrd-ui-refresh-UIPERF-PRINCIPALS` 4c3c34bde, 49 files uncommitted | Implementer stopped | Resume |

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
