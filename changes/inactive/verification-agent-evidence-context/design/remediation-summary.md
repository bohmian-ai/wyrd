# Experiment SQL remediation: summary for alignment

> Superseded by the maintainer's design reset. Only Bifrost client updates and
> table-schema decisions remain approved. Other decisions/recommendations below
> are historical and must not guide implementation. See the
> [replacement TASK-006–008 proposal](tasks-006-008-proposal.md).


Status: summary for review, not an approval record. Maintainer-approved
decisions live only in [sql-remediation-decisions.md](sql-remediation-decisions.md)
(decisions 1-32); the table design is in [experiment-tables.md](experiment-tables.md).
Where this summary and the decisions file differ, the decisions file wins.

This summary predates the subsequent design discussion. Decisions 33–47 and
the [current proposal](synchronous-bifrost-proposal.md) supersede its affected
schema questions and write/read recommendations. In particular, native table
references share `experiments.artifacts`, acknowledged writes already exist,
the existing Bifrost SDK remains the OLAP client, and general update/delete
is deferred. Consult the proposal for the current remaining questions.

## Where we are

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`,
  branch `change/verdict-response-mapping`.
- Change packet: `changes/active/verification-agent-evidence-context`
  ("Experiment tracking, Artifact inspection and bounded Agent context").
  `spec.md` is at revision 19 (uncommitted maintainer edit approving updated
  TASK-006-008).
- Tasks:

| Task | State |
|---|---|
| 001 External MCP registration | complete |
| 002 Agent tool sources | complete |
| 003 Experiment tracking core | complete (accepted through 003A) |
| 003A Storage queries and table outputs | complete |
| 003B Authorization parent | complete (review PASS at `cebcf8689`) |
| 004 Recording SDKs | review r11 PASS; task file still says `proposed` |
| 004A Standard SDK projections | review r2 PASS; task file still says `proposed` |
| 005 Artifact inspection | complete (review r3 PASS) |
| 006 Experiment UI | paused by this remediation; to be redone in React |
| 007 Agent context compaction | not started |
| 008 Experiment review smoke | waits on 006 and 007 |

## Why the remediation exists

TASK-006 built a SvelteKit Experiment UI. A measured walk through one
Experiment (open, Metrics, Artifacts, File, Plots, Hardware) issued **204
PostgreSQL statements** at small size, growing with data (Plots went from 36
to 245 statements at large size). Wyrd is a high-throughput system, so the
maintainer rejected it. Measurement: per-route trace counts from the TASK-006
journey (`sqlx::query` events per request span).

Where the statements came from:

- About 70%: authentication repeated per request. The browser session lookup,
  tenant authority loaded directly (`TenantAuthority::load`, bypassing
  `AuthorityCache`), and the UI server calling `/auth/browser/session` before
  every data call.
- Each Experiment read resolved the tenant SYSTEM account
  (`SELECT id FROM wyrd.auth_service_accounts ...`) and ran as SYSTEM,
  bypassing caller RBAC (`history.rs:980`, `storage/inventory.rs:365`).
- Card open: about 24 statements (Card row, relationships, binding, drift and
  Repository status for every kind).
- Experiment reads rebuilt current Run state from the Bifrost revision log,
  counted all child rows for "completeness", aggregated every metric point for
  latest values, folded all object history for file lists, and ran
  `SELECT DISTINCT` over hardware samples.
- Every plot thumbnail repeated session plus metadata work.

## Target outcome

A warm Experiment walk costs about 3 PostgreSQL statements (opening the Card),
plus at most 1 Oracle cut refresh per Bifrost table that changed since the last
read. Counts do not grow with Run size, file count or Run count. Every read runs
as the signed-in user or service under its own RBAC.

## Approved direction (decisions file is authoritative)

**Authentication (1-3, 28, 29)**
- Browser requests use the existing `AuthorityCache`; full check at login.
- Browser session validity: standard short-TTL cache in Rust (`wyrd-auth`),
  5 seconds per server, keyed by tenant + SHA-256 of the token; concurrent
  misses share one load via `Flights`. Revocation deletes the entry on the
  handling server immediately; others within 5 s. A failed reload refuses.
  Absolute 12 h expiry and the 5 min recent-login window computed per request
  (the cache stores sign-in time, never a `recent` flag). The reload query
  joins tenant name and username so `/auth/browser/session` is 0 statements
  warm. No listener, revision counter or migration.
- The UI server fetches identity only for page renders; data routes forward
  the cookie.

**Authorization (4)**
- Every read runs as the signed-in user or service. The Experiments SYSTEM
  read path is deleted. Scheduled/background work runs as its owner with
  current permissions; SYSTEM only for internal maintenance.

**Cards (5)**
- Take the `change/wyrd-ui-refresh` Card read commits (`2db5590f58`,
  `a71d0e441`, `92a1d81fe`, `da1b9fd9e`, `259525da1`); Repository status only
  for Repository Cards, drift status only for drift Verifiers; no Card cache.
  (These commits are already in the React branch; see below.)

**Experiment tables (10-13, 16-18, 20)**
- `wyrd.experiment_runs` (PostgreSQL): write-path gate only (start/request
  retry, sequence, refusing writes after close, building history rows).
  `state` JSONB removed; metadata becomes columns (`run_name`, `description`,
  `labels`, source fields, hardware state, `start_hash`).
- `bifrost.experiments.runs`: append-only Run history, a row per metadata
  change staged via the Scribe outbox after commit; no `expected_*` columns.
- `parameters`: unchanged; first value wins; `ExperimentParameterConflict`
  removed.
- `metrics`: sort adds `observed_at DESC` after `step DESC`.
- `hardware`: plain samples (`experiment_card_uid, run_id, name, value,
  observed_at`).
- `associations` and `log_card` deleted.
- New `artifacts (run_id, run_started_at, path, storage_path, recorded_at)`,
  path unique per Run, joined to `storage.objects` on `storage_path`.
- New `run_cards (run_id, run_started_at, card_uid, card_kind, card_name,
  card_version, recorded_at)` for Cards the Run registered.
- `storage.objects` unchanged, read as an event log.

**Experiment reads (8, 9, 14, 15, 21-23, 31, 32)**
- The UI reads Runs only from Bifrost: latest `experiments.runs` row per Run.
- Every Bifrost read filters on `run_id` and partition time; start time comes
  from the UUIDv7 `run_id`, end from the latest record or now.
- Latest metric: `ORDER BY step DESC, observed_at DESC, ... LIMIT 1`.
- Status from the latest record; all completeness counting deleted.
- Runs search: one operation for UI and SDK `search_runs`, MLflow filter
  syntax parsed by the existing `normalize_predicate` (Observe's grammar) with
  a resolver for `attributes.*`, `labels.*`, `params.*`, `metrics.*` (joins);
  required start window, `order_by`, cursor.
- Full SQL via the existing Query page ("Open as SQL").
- `read_cut_cached` misses share one load (`Flights`).
- UI passes the Experiment `card_uid`; `card:read` from `AuthorityCache`.

**UI (19, 24, 25)**
- Each page/tab loads only its own data, prefetched on hover, loaded on click;
  use the framework as is, no custom memo/cache/cancellation layer.
- Thumbnails: plain `<img loading="lazy">`, one server call each,
  `Cache-Control: private, immutable` with sha256 ETag.

**Proof (26) and text (27)**
- Extend the existing UI journey test: count `sqlx::query` events per request
  with a test-only tracing layer; assert 0 PostgreSQL statements warm, about 3
  on Card open, Bifrost query counts per interaction, `run_id` + time filters
  on every Experiment query, identical counts at small and large sizes.
- One spec revision plus architecture updates. **Correction:** this must be
  revision **20**, since spec.md is already at 19.

## New fact: the React UI branch

`thorrester/wyrd-ui-react` is declared done:

- Contains all of `change/wyrd-ui-refresh` and current `main`.
- SvelteKit UI deleted; React Router app in `crates/wyrd/wyrd-server/wyrd-ui/app`.
- No Experiment pages (nothing calls `/v1/experiments`); `FilePreview` ported
  from this branch.
- `browser_sessions.rs` unchanged, so auth decisions are still needed.
- React UI server already calls `/auth/browser/session` only for `/account`
  (`app/lib/board.integration.test.ts:612`), so decision 3 is likely done.
- This branch: 279 commits since the shared base `29a439af3`; only 10 touch the
  Svelte UI, 242 are server/SDK work.

Consequences, pending maintainer approval:

- Decisions 19, 24, 26 restated in React Router terms (route loaders,
  `<Link prefetch="intent">`, test in `app/lib/*.integration.test.ts`).
- Decision 5 needs no isolation workaround; the Card read commits and
  `Flights` arrive with the merge.
- TASK-006 replanned as a React Experiment workspace.

## Open schema questions

Six schema questions found while writing full table schemas are listed under
"Open questions" in [experiment-tables.md](experiment-tables.md); they need
maintainer decisions before spec revision 20.

## Work to do, in order

1. Maintainer commits (or approves committing) the uncommitted packet,
   architecture, skills, `TESTING.md` and `mise.lock` edits.
2. Merge `thorrester/wyrd-ui-react` (or `main`, if React lands first) into this
   branch. Accept deletion of the Svelte UI; resolve server conflicts in favour
   of the approved decisions.
3. Write spec revision 20 (`$wyrd-spec`) from decisions 1-32; maintainer
   approves. Update `wyrd-security-posture.md`, `bifrost-design.md`,
   `wyrd-design.md` in the same pass.
4. Plan remediation tasks (`$wyrd-plan`), roughly: auth; caller-only reads;
   Card reads; Experiment tables and writer; Experiment reads and search;
   React Experiment UI (new TASK-006); read-count journey.
5. Implement and review each task; then TASK-007, then TASK-008.

## Questions for the reviewing model to research

1. Merge size: test-merge `thorrester/wyrd-ui-react` into this branch in a
   throwaway worktree; list conflicted files outside the deleted Svelte UI.
2. Confirm the React UI server never calls `/auth/browser/session` on data
   routes, and how it forwards the session cookie.
3. Does the React app's loader/prefetch model support per-tab loading as in
   decisions 19/24 without a custom layer?
4. Which completed-task behaviour and tests (003, 003A, 004, 004A, 005) break
   under the table changes (associations, `log_card`, parameter conflict,
   hardware columns, `state`, `expected_*`), so the remediation tasks own them.
5. Any Bifrost query path that still issues PostgreSQL statements per query
   besides the Oracle cut (the trace showed only `vala.oracle_read_table_cut`).
6. Whether the React branch changed anything in `wyrd-server` Experiment,
   storage or auth code that conflicts with decisions 4, 14, 21 or 32.
7. Whether moving every UI read to Bifrost (decision 21) leaves any UI page
   needing PostgreSQL Run state.

## Rules the reviewing model must keep

- Read-only unless the maintainer says otherwise; no commits, no `git config`,
  no bare `git stash`.
- Follow `AGENTS.md`; standard practice over invention; no caches beyond what
  the decisions name; every read under caller RBAC.
- Report findings against decision numbers; propose changes, do not edit the
  decisions file.
