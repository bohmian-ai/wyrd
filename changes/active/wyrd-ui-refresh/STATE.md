# wyrd-ui-refresh state

Snapshot: 2026-11-27. The maintainer drives from here. Nothing is running: every
implementer and reviewer is stopped. This file replaces
`orchestration-status.md` as the record of current state.

## Repository

| Item | Value |
|---|---|
| Change branch | `change/wyrd-ui-refresh` at `bce7e1c5a`, clean |
| Disk | All `target/` directories deleted on 2026-11-27 (main checkout and every worktree). 1.4 TB free. The first build in each worktree is cold. |
| Complexity audit | Codex, read-only, running. Output: orchestrator scratchpad `audit-complexity-result.md`; to be copied to `review/complexity-audit/report.md` |

## Merged into the change branch

| Work | Merge | Last review |
|---|---|---|
| TASK-003 Saved analytics | merged | PASS |
| TASK-004 Usage | merged | PASS |
| TASK-005 Gateway | merged | PASS |
| TASK-006 Platform performance | merged | PASS |
| TASK-007 Query workbench | merged | PASS |
| TASK-008 RUM | `26db70f9b` | UIPERF r3 PASS |
| TASK-009 Expiration | merged | PASS |
| TASK-010 Gateway cache remediation | `7d156e9c4` | r3 PASS |
| verification-workflow-ui (PR review UI) | `5c678f69a` | finished on its own branch |
| UIPERF-UNOWNED (`cards.lookup`, `cards.related`, inbound pages) | `ae8887d72` | r5 PASS (`ca8ea8fcf`) |

Merged code is not exempt from the complexity audit. A PASS verdict there
checked budgets and proofs, not simplicity or mock alignment.

## Open tasks

### UIPERF-PR-REVIEWS: PR page on `bifrost.github.pull_request_reviews`

- **Worktree:** `wyrd-ui-refresh-UIPERF-PR-REVIEWS`, branch `task/wyrd-ui-refresh/UIPERF-PR-REVIEWS`, head `b73be90b1`.
- **Review:** mid-task review M1 FIX_REQUIRED, 11 findings, records in that worktree under `review/uiperf-pr-reviews-m1/`.
- **Committed:**
  - FIND-1: Oracle plans scans without reading footers (`a85e4861d`), and orders published files newest-first for sorted LIMIT in every session (`b73be90b1`).
  - FIND-2: title and GitHub link frozen at admission.
  - FIND-4: five sort keys.
  - FIND-5: provider identity.
  - FIND-6: history paging.
  - FIND-7: generation-only pins.
  - FIND-9: members assembled in SQL.
  - FIND-10: StatementCapture through the native harness (`e7f27ab4d`): one Bifrost statement per navigation at 10 and 10,000 generations.
  - FIND-11: custom-role Repository readers.
- **Uncommitted, half done:** FIND-8, the handoff-acknowledged column. Files: migration `20261127000000_pull_request_handoff_acknowledged.sql`, `components/github/pull_requests.rs`, `wyrd-sql` `verifier_executions*.rs`, `pg_github_pull_requests.rs`, `bifrost-design.md`.
- **Not started:** three red oracle-lane tests:
  - `published::published_cache_pruning_and_shutdown_are_production_governed`
  - `distributed::pg_bifrost_selective_predicate_and_projection_prune_distributed_reads`
  - the cancellation phase of `published::footer_read_stall_ends_at_query_deadline`
- **Maintainer position:** the Oracle and Bifrost fixes are needed and kept. The PR page SQL is subject to the complexity audit.

### TASK-002: Observe Overview

- **Worktree:** `wyrd-ui-refresh-TASK-002`, head `9aec7b437` (merged the change branch). 4 files uncommitted from a stopped remediation implementer: `observe.ts`, `ui-library.integration.test.ts`, `ui-pages.integration.test.ts`, `wyrd-sql` `cards/lookup.rs`.
- **Review:** UIPERF r1 FIX_REQUIRED, records `review/uiperf-002-r1/` on the change branch (`bce7e1c5a`). Findings: FIND-TASK-002-7 (`ui:check` fails on the missing `lookupCards`), -8 (Services population), -9 (stale evidence), plus open audit items UIPERF-002-1, -2, -3, -5 and -6.
- **Defect:** the Overview SQL (`packages/ui/src/lib/observe.ts` `overviewQueries`, around line 1311) packs panels into `GROUPING SETS` queries with flag columns that TypeScript splits apart. It folds the Service selection into CASE flags, and deduplicates spans with `GROUP BY trace_id, span_id`. It must be rewritten as plain per-panel queries.
- **Open decision:** what a Services row counts (see `design/closeout.md`).

### TASK-001: Home and Service, Model and Data pages

- **Worktree:** `wyrd-ui-refresh-TASK-001`, head `5993baab6`, clean.
- **Review:** UIPERF r1 FIX_REQUIRED (FIND-TASK-001-18..22, `review/uiperf-001-r1/`). Later commits address count pins and predecessor lookup, but have not been reviewed.
- **Blocked:** FIND-20 consumes VERIFY's `verifier_ref`.

### UIPERF-VERIFY: Verify page

- **Worktree:** `wyrd-ui-refresh-UIPERF-VERIFY`, head `05c931ca3`, clean. Stopped by the maintainer.
- **Review:** r1 FIX_REQUIRED (`review/uiperf-verify-r1/`).
- **Known cleanup:** WIP commit `898907b00` holds a review-set rewrite that PR-REVIEWS supersedes. Its review-set and PR-page hunks must be reverted (`observe.ts` around lines 1695–1835, `ReviewSets.svelte`, the repositories/pulls routes). Its Verify-page work (Verifier discovery and labels from `verifier_ref`) is kept.

### UIPERF-PRINCIPALS: Roles and settings pages

- **Worktree:** `wyrd-ui-refresh-UIPERF-PRINCIPALS`, head `f66167adf`. Stopped by the maintainer.
- **Review:** r2 FIX_REQUIRED.
- **Dirty:** a half-finished merge of the change branch (MERGE_HEAD `2c5a3c6d1`), 127 changed files, 9 unresolved:
  - `gen_schemas.rs`
  - `principals/access.rs`
  - `pg_principal_roles.rs`
  - `ui-pages.test.ts`
  - settings `(admin)/+layout.server.ts`
  - `secrets/+page.server.ts`
  - `secrets/+page.svelte`
  - `wyrd-sql` `auth/mod.rs`
  - `auth/principal_directory.rs`
- **Remaining scope:** a Roles member count via one GROUP BY; whole-page measurements for the GitHub, Gateway and Secrets settings pages; caller pins.

## Maintainer rulings in force

The rulings are recorded at the end of `implementation-plan.md`. The ones this state depends on:

- **Surfaces:** reads ship over HTTP and the UI only, unless a spec names more. No SDK, CLI or MCP projection requirement.
- **Storage:** verification history lives in Bifrost. Verification never reads PostgreSQL.
- **PR review generations:** `bifrost.github.pull_request_reviews`, as approved in proposal-r2 and fixed by the eight approved deviation items.
- **Oracle:** sorted LIMIT stops early on every Bifrost read, and files are pruned before their footers are read.
- **FIND-8 recovery:** a handoff-acknowledged column with a partial index. Waiting inside the admission transaction is rejected.
- **Card reads:** outbound relationships only. Inbound relationships are paged through `cards.related`.
- **Mocks:** the approved mocks are the source of truth for what each page shows.

## Next

See `design/closeout.md` for the closeout proposal and its open decisions. No
work restarts until the maintainer approves it.
