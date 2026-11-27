# wyrd-ui-refresh orchestration status

Snapshot: 2026-11-26, change branch `change/wyrd-ui-refresh` at 21a88d55d.
Maintainer rulings live at the end of `implementation-plan.md`; this file only
tracks execution state.

## Current state

TASK-010 passed review r3 and merged (`7d156e9c4`). The hold is lifted. Every
paused task has a new implementer, which first commits the previous WIP and
merges the change branch; the common brief is in the orchestrator scratchpad
(`resume-rules.md`). TASK-002 waits for UNOWNED to merge.

Six UIPERF reviews returned FIX_REQUIRED (records `21a88d55d`); each remediation
is back with its implementer. Verifier result rows now carry `verifier_ref`
(ruling `318526b63`): VERIFY produces it, TASK-001 deletes the UID enrichment.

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
| 001 Core pages | `wyrd-ui-refresh-TASK-001` b48a122d2 | Review r1 FIX_REQUIRED (FIND-TASK-001-18..22) | `uiperf-001-r1/TASK-001-R1-performance-closure.md`; -20 consumes VERIFY's `verifier_ref` |
| 002 Observe | `wyrd-ui-refresh-TASK-002` bf04f2c1d, clean | Candidate reads Card descriptions with one `cards.lookup` | Review after UNOWNED merges (it needs `cards.lookup`) |
| 003 Saved analytics | `wyrd-ui-refresh-TASK-003` e48371cea | Review r1 FIX_REQUIRED (FIND-TASK-003-17, -18) | bounded Share grant page, chart-picker continuation |
| 005 Gateway | `wyrd-ui-refresh-TASK-005` a4504099e | Review r1 FIX_REQUIRED (FIND-TASK-005-9..12) | bounded model enumeration, selector continuation, percentile latency proof, budget facts after save |
| 008 RUM | merged `26db70f9b` | UIPERF r3 PASS | none |
| UNOWNED (`cards.lookup`, `cards.repositories`, `cards.related`) | `wyrd-ui-refresh-UIPERF-UNOWNED` f6d660ef2 | Review r2 FIX_REQUIRED (FIND-1, -4, -6, -7) | bounded root relationships, drop version-history dependency, Repository-policy latency, py lanes. Merges first |
| VERIFY (UNOWNED 3, 4, 5, 11, 12, `verifier_ref`) | `wyrd-ui-refresh-UIPERF-VERIFY` a73ac5712 | Review r1 FIX_REQUIRED (UNOWNED-4, -5, -12, wyrd-spec `verifier_ref` contract, FIND-UIPERF-VERIFY-1) | `uiperf-verify-r1/UIPERF-VERIFY-R1-close-history-and-proof.md`, plus the shared SYSTEM lookup below |
| PRINCIPALS (UNOWNED 8, 9, 13, 14) | `wyrd-ui-refresh-UIPERF-PRINCIPALS` bf52bb058 | Review r1 FIX_REQUIRED (FIND-1..4) | measurements, count assertions, client projections, no sealed credentials in Operator list |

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
