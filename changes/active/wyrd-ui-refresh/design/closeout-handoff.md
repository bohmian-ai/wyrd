# wyrd-ui-refresh closeout: design handoff

Written 2026-11-27 for a fresh planning session. It records what the maintainer
has decided, what is still open, what every draft is worth, and the facts
already verified against the code. Nothing in this file is a decision unless
it is listed under "Settled". Where an agent recommended something, it is
labeled as that agent's recommendation.

Resumed-design update, 2026-11-27: the maintainer has since dropped the
FIND-8-specific acknowledgment column, index and recovery scanner. All older
instructions here to retain or finish that machinery are superseded by
[the current disposition](closeout.md#find-8-dedicated-history-recovery-dropped-2026-11-27).
The three-task grouping is now approved in closeout.md. Other unapproved draft
recommendations remain unapproved.

Implementation update, 2026-11-27: the maintainer is now implementing closeout
items one at a time in the core worktree. Section 1a records what has landed
(uncommitted) and the rulings behind it. The Observe Overview ruling there
amends D1 in section 3.

## 1a. Implemented one by one (core worktree, uncommitted)

Each item below was requested or approved by the maintainer in the 2026-11-27
review session. It is verified by the named tests and not yet committed.

### Observe Overview: smaller layout, plain reads (maintainer: "agree")
Compared against OpenObserve (`web/src/views/OverviewTab.vue`,
`web/src/plugins/traces/ServicesCatalog.vue`), whose service list is one
`GROUP BY service_name` over raw spans, traces only, with no charts.

- **Kept:**
  - the stat tiles: requests, error rate, p95, error logs and traced services;
  - the three trend charts, each its own panel;
  - the Services table;
  - Recent failures.
- **Removed from the page:**
  - the Signal coverage panel and its Delayed/stopped logic (the fixed 15-minute lag);
  - the "through HH:MM" detail;
  - the population paragraph;
  - Service descriptions and the Card read behind them;
  - the logs-only and metrics-only rows, and the Error logs and Last signal columns.

  The Services table is traces-only: requests, errors, error rate and p95, with Traces and Logs links.
- **Partial badge and note:** removed earlier in the same session ("follow what others do").
- **Population (amends D1):**
  - The tiles and charts count root spans (`parent_span_id IS NULL`) under the selection's WHERE.
  - Each Service row counts that Service's own **entry spans**: `kind IN (2, 5) OR parent_span_id IS NULL`, that is OTLP server and consumer spans plus the roots it starts. This is the Datadog/Grafana practice.
  - So a Service row's requests no longer sum to the tenant total, and "every figure sums the same rows" no longer holds for the table.
  - Trace-membership attribution (`trace_id IN (SELECT …)`) is gone from the Overview.
- **Reads:** one wave of 9 plain Bifrost reads, with no Card read and no per-row read (`packages/ui/src/lib/observe.ts`, `overviewQueries` and `loadObserveOverview`):
  - the three charts, each answered by its own portable SQL, which is also its `executed`;
  - whole-range root totals;
  - log totals;
  - Services grouped by `service_name, service_version, deployment_environment`, `LIMIT 201`;
  - failed roots, `LIMIT 6`;
  - `SELECT DISTINCT` Service choices and environment choices, each `LIMIT 201`, over the whole range.
- **Deleted:**
  - span dedup (`rootsOf`; per A3, the seed now re-sends the identical export, which the batch fence absorbs);
  - GROUPING SETS, the `selected` flags, `flagged()` decoding, and the per-signal choice reads;
  - the greedy Card pages;
  - the `name_version` Card filter field and its test (`crates/wyrd/wyrd-sql/src/queries/cards/field_resolver.rs`), whose only caller this was.
- **Tests:**
  - unit: `ui-pages.test.ts`, the Overview tests;
  - integration: `ui-library.integration.test.ts`, "Overview counts each observed root once and each Service its own entry spans" and "Overview latency is exact and its Services list stops at its bound" (201 entry-span Services, truncated at 200, one 9-read batch);
  - browser: `ui-pages.integration.test.ts`, "Observe Overview investigates one population…";
  - the full fast lane: 196/196 pass.
- **Not yet done:**
  - the approved mock (`design/mock/src/observe/Overview.svelte`) still shows coverage, descriptions, the logs/metrics rows and Partial;
  - `spec.md` REQ-005 and the Overview read budget still describe D1 and the old reads;
  - no StatementCapture or EXPLAIN test was added for the new reads.

  Each needs the maintainer's go-ahead.

### Other UI feedback applied this session
- **Verify:** Executions and By Verifier are separate chart panels.
  - Execution buckets are 48 per range, sized in `observe.ts` (`EXECUTION_BUCKETS`) and passed to `Chart` as `bucket`.
  - By Verifier stays at the top 3 plus "N more".
- **Verify executions table:** fixed table layout with ellipsis, so it no longer scrolls sideways; the 880px minimum and sticky columns are gone (`RecordTable.svelte`).
- **Observe signal pages:** the overview charts are separate panels (`observe/+layout.svelte`).
- **Query:** the schema sidebar collapses (`Workbench.svelte`, the "Schema and examples" button).

## 1. Where things stand

- **Branch:** `change/wyrd-ui-refresh` at `bce7e1c5a`. No source changes since.
- **Uncommitted, untracked design work** under `changes/active/wyrd-ui-refresh/`:
  - `STATE.md`: task and branch state. Its "Complexity audit … running" row is stale; the audit is finished.
  - `design/closeout.md`: the closeout design, with decisions A1–A6, D1, Q1, Q3, Q4 and Q5. Its section C (an 11-step plan) and Q4's last sentence are superseded by the rulings below.
  - `review/complexity-audit/report.md`: the Codex complexity audit, with 28 findings, a mock-gap table and target query sets.
  - `design/closeout-proposal/`: the r1 diagnostician draft, rejected.
  - `design/closeout-proposal-r2/`: the r2 diagnostician draft, incomplete (see section 4).
  - `design/closeout-handoff.md`: this file.
- **Nothing is running.** No implementer, reviewer or Codex process is active. The maintainer stopped the r3 pass.
- **Every page is already merged:** TASK-001 to 010, their UIPERF remediation, UIPERF-UNOWNED and verification-workflow-ui. The closeout fixes how those pages read data. It does not rebuild them.
- **Five unmerged branches are frozen and never merged:**
  - `task/wyrd-ui-refresh/TASK-001` (`5993baab6`)
  - `TASK-002` (`9aec7b437`)
  - `UIPERF-PR-REVIEWS` (`b73be90b1`, plus uncommitted FIND-8 work in `../wyrd-ui-refresh-UIPERF-PR-REVIEWS`)
  - `UIPERF-VERIFY` (`05c931ca3`)
  - `UIPERF-PRINCIPALS` (`f66167adf`; its worktree has a half-finished merge, MERGE_HEAD `2c5a3c6d1`, with 9 conflicted files)

## 2. What the maintainer asked for

1. Simple queries.
2. Prevent recurrence through preferences, AGENTS.md and task packets.
3. Delete the convoluted queries.
4. Align the pages to the approved mocks.
5. A status on every task (STATE.md).
6. A full audit (done).
7. A decision-complete closeout plan, with the detail written out. Thin detail is how this change went wrong.

## 3. Settled (maintainer decisions; do not reopen)

### Process and structure
- **Exactly three closeout tasks, logically grouped.** "The original packet was 8 tasks. A remediation shouldnt be 17." The grouping suggested in the r2 brief:
  - storage and server owners;
  - Observe and verification pages;
  - Cards and settings pages plus the final checks.

  The maintainer has not ruled on whether that is the grouping; the count of three is the ruling.
- **One core worktree:** this checkout, on `change/wyrd-ui-refresh`. All work happens there, one task at a time. There are no per-task worktrees.
- **Findings concern the core worktree.** Each cites change-branch file:line. Branch-only code is judged only in a separate branch-salvage section.
- **The old task branches are never finished or merged (D3).** They are kept, not deleted.
- **Salvage is by behavior, not line ranges.** For each kept item, state the behavior, the branch files and symbols to use as reference, and what must not come along. The implementer writes it fresh.
- **Run everything by the maintainer before acting.** Agents recommend and the maintainer decides. No relaunching agents, changing briefs or capping output without approval.

### Standards (`design/closeout.md`, Decisions)
- **A1:** plan rule 2 becomes the "use common sense when writing SQL; one query per panel beats one giant packed query" wording.
- **A2:** in AGENTS.md "Reads have budgets", budgets are ceilings, not targets. EXPLAIN becomes storage-specific:
  - PostgreSQL shows the intended index without a full scan;
  - Bifrost shows partition and file pruning.

  "Without a sort" is dropped for Bifrost.
- **A3:** UI SQL never compensates for a storage guarantee. Span dedup is deleted, and identical OTLP retries are absorbed by the batch fence (`architecture/bifrost-design.md:259`).
- **A4:** reviews check the mock and plainness first. A finding names a user-visible defect or a budget that grows with rows, and writes the plain fix. Escalate after two FIX_REQUIRED rounds.
- **A5:** existing packets are not rewritten; their read tables are marked as replaced. AGENTS.md "Changes" gains: "Page task packets list each mock panel and its plain SQL."
- **A6:** a Wyrd Factory preference was submitted and is pending there. Any new table, migration, engine change, public contract or filter field, or test harness needs maintainer approval first.

### SQL and pages
- **SQL rule:** a page lookup is a plain SELECT with WHERE on the time range and stamped columns, GROUP BY, ORDER BY and LIMIT.
  - Forbidden: GROUPING SETS, flag columns, CASE-selected shapes, and tagged result sets split apart in code.
  - The query count must not grow with rows, but it need not be minimal. No per-row (N+1) reads.
- **Metrics (maintainer override, replaces Q4's server fallback):** "All mocked metrics are aggregations and percentiles. Datafusion can easily handle them. They should also all obey the standard filters and time partitioning columns as is best practice in datafusion."
  - No server metric functions and no math in the browser.
  - The second sentence of Q4 in `closeout.md` ("Anything Bifrost SQL cannot express goes to the server") is withdrawn.
- **D1, the Overview** (amended 2026-11-27, see section 1a: Service rows now count entry spans):
  - requests, errors and latency count root spans (`parent_span_id IS NULL`), attributed to the root's stamped `service_name`, `service_version` and `deployment_environment`;
  - selections are WHERE predicates;
  - every figure sums the same rows;
  - REQ-005's request clause (`spec.md:135-140`) is replaced with this text.
- **Rejected and to be deleted:**
  - the `name_version` Card filter field: `crates/wyrd/wyrd-sql/src/queries/cards/field_resolver.rs:11,21,63`, its test at `:125`, and the callers at `observe.ts:1210,1356,1425`;
  - the `max(CASE WHEN <selection> …) AS selected` ordering at `observe.ts:1300,1319,1321`.
- **Q3, Service "By component":** match the mock.
  - One row per declared component plus the "no component" row, from one `GROUP BY subject_card_uid`.
  - Delete the "this Service" and "other subject" rows (`ServiceOverview.svelte:147-153`) and TASK-001's `pageOthers`.
  - The Signals panel holds the Service's totals.
- **Q1, drift data exists:**
  - per-feature scores are in `bifrost.verification.execution_outputs.output`, joined to `results` by `result_id` (`architecture/bifrost-design.md:461-466`);
  - raw samples are in `bifrost.drift.observations`;
  - the audit's #5 "no result_features table" premise is wrong.
- **Q5, permissions:**
  - every query runs as the viewer, against the principal's own grants (`architecture/bifrost-design.md:2438-2454`);
  - every task's acceptance checks that a panel returns only readable rows and refuses without the needed grant.

### Kept from existing rulings (`implementation-plan.md`, end; `STATE.md`)
- From PR-REVIEWS:
  - the Oracle fixes (sorted LIMIT through every source, footer-free planning, newest-first published files);
  - the `bifrost.github.pull_request_reviews` table and its eight approved deviation fixes;
  - FIND-8-specific acknowledgment/recovery is now dropped; see the resumed-design update above. Waiting inside the admission transaction remains rejected.
- Verification never reads PostgreSQL; history lives in Bifrost.
- UIPERF reads ship over HTTP and the UI only. There is no SDK, CLI or MCP projection requirement.
- Card reads carry outbound relationships only. Inbound relationships are paged through `cards.related`.
- The mocks are the source of truth:
  - `changes/active/wyrd-ui-refresh/design/mock/`
  - `changes/active/verification-workflow-ui/design/mock/`

### Rejected outright
- The r1 draft:
  - 17 tasks;
  - salvage instructions by line range;
  - the CLOSE-06 metrics SQL (nested CASE, windows, array indexing);
  - unreadable internal codes;
  - unjustified machinery: a `version_precedence` column plus a SQL function, a new Verify "execution row" projection, and a 100,001-candidate facet decoder.
- Metrics as server functions.
- "Overcomplicated spec" text in general.

## 4. The drafts: what each is worth

| Artifact | Use it for | Do not trust |
|---|---|---|
| `review/complexity-audit/report.md` | The list of convoluted code by file:line; mock gaps | Its SQL names and its #5 drift claim. r2 checked the names (section 5). |
| `design/closeout-proposal/` (r1, 4,645 lines) | Detail: per-finding analysis (`findings-disposition.md`), the delete list X01–X27 and test deletions, and commit-level salvage evidence | Its task split, its SQL, and the machinery listed under "Rejected" |
| `design/closeout-proposal-r2/` (827 lines) | Three-task skeleton; verified name corrections (`findings.md`, end); behavior-based branch salvage tables (`delete-list.md:61-125`); its ten draft decisions | Its detail level, its metrics position, and its packed SQL (listed below) |

**Why r2 is thin:** the r2 brief, written by the orchestrator and not approved as a length rule by the maintainer, capped `proposal.md` at 200 lines, each task at 250, and each finding at "one short row". The detail the maintainer asked for was cut to fit. The fresh session should not carry those caps forward.

**r2 is partially edited.** The stopped r3 pass rewrote parts of `proposal.md` and `findings.md` at 13:47. It left `delete-list.md` and the three task files at their 13:38–13:39 r2 state. No "r3 changes" list was written, so a reader cannot tell what changed. Treat those two files as mixed r2/r3 text.

**Known defects in r2, found by the orchestrator against the code (not maintainer rulings):**
1. **Metrics.** r2 proposed dropping derived histogram views, claiming plain SQL cannot compute percentiles from stored buckets.
   - That contradicts the maintainer's override.
   - The pinned DataFusion has `approx_percentile_cont_with_weight` (`~/.cargo/git/checkouts/datafusion-44e2ebb5250b7f6f/1a0f1af/datafusion/functions-aggregate/src/approx_percentile_cont_with_weight.rs:184`).
   - `bifrost.metrics.points` stores `explicit_bounds`, `bucket_counts`, `histogram_*`, `aggregation_temporality` and `is_monotonic` (`crates/vala/vala-bifrost-redux/src/tables/metrics/points.rs:112-140`).
   - Not yet verified: whether unnesting two list columns in one SELECT zips them in that DataFusion revision.
2. **Packed SQL still present:**
   - `tasks/CLOSE-2-observe-verification.md:48`: the Overview Services table, a spans/logs/metrics UNION joined back together.
   - `tasks/CLOSE-2-observe-verification.md:166-197`: the Verify list, a roughly 1,550-character chain of steps with a CASE for status, repeated about 8 times.
   - `tasks/CLOSE-3-cards-settings-closeout.md:31,33,193,198`: version ordering through a regex, ARRAY and CASE prerelease key.
   - The rest of the task SQL has not been checked line by line.
3. **Missing detail.** There is no per-panel breakdown in the tasks: mock panel, current code, final SQL, statement count at two sizes, deletions, test rewrites, acceptance, required grant.

**Direction given to the stopped r3 pass** (the maintainer said "yes" to sending it back with these instructions; the pass never finished, so confirm them in planning):
- weighted percentiles over the unnested buckets;
- counter increments as `sum` for delta temporality and per-series max minus min for cumulative, with counter resets as a documented limitation;
- one plain query per source per panel, merged by key in rendering;
- the Verify list as separate page-bounded reads;
- version ordering as `ORDER BY version_major, version_minor, version_patch, version_is_prerelease, version, card_uid`. The known ceiling: prerelease tags compare as text, so `rc.10` sorts before `rc.2`.

## 5. Facts verified against the code

- **Bifrost time columns:**
  - `traces.spans.start_time_unix_nano`
  - `logs.records.time_unix_nano`
  - `metrics.points.time_unix_nano`
  - `verification.results.ended_at`
  - `verification.execution_outputs.ended_at`

  All are timestamps.
- **Bifrost tenancy:** there is no `tenant_id` column.
- **Stamped columns:**
  - `service_name`, `service_version`, `deployment_environment`, `workload_card_uid`, `subject_card_uid` and `run_id`;
  - `subject_card_uid` is nullable and set from `wyrd.card_uid` only when the scope confirms it;
  - error status is `status_code = 2`, and a root is `parent_span_id IS NULL`.
- **Metric points:**
  - scalars are `int_value` and `double_value`;
  - temporality is 1 for delta and 2 for cumulative;
  - `series_id` identifies a stream.
- **`verification.results` columns:** `result_id`, `execution_id`, `execution_status`, `verdict`, `verifier_version`, `verifier_card_uid`, `binding_id`, `group_id`, `trigger_identity`, `window_start`, `window_end`, `started_at`, `ended_at`, plus stamped columns.
  - Source: `crates/vala/vala-bifrost-redux/src/tables/verification/results.rs:46-60`.
- **`verification.execution_outputs`:** `result_id`, `execution_id` and `ended_at`, plus `output` (Variant, sensitive, needs the elevated payload permission).
- **Variant functions** in the pinned DataFusion: only `variant_get`, `variant_get_text` and `to_json` (`datafusion/functions-variant/src`). None expands a list.
  - So the failed requirement IDs inside `output` cannot be filtered with ordinary list SQL. That is why r2 proposes a typed column (decision 3 below).
- **PostgreSQL `wyrd.cards`:**
  - `version_major`, `version_minor`, `version_patch` and `version_is_prerelease` exist; `version_precedence` does not (`crates/wyrd/wyrd-sql/migrations/20260601000006_cards.sql:23`);
  - statuses include pending, active, deprecated, failed, expired and deleted.
- **Percentile functions:** DataFusion supports `approx_percentile_cont(value, fraction)` and `percentile_cont(...) WITHIN GROUP`. Oracle's revision is set at `Cargo.toml:306`.
- **Mocks:**
  - the Platform Performance mock (`design/mock/src/admin/perf-data.js:1-60`) shows per-replica percentiles and per-bucket counter increments;
  - Service Charts shows Custom metrics (`ServiceCharts.svelte:269-276`);
  - the Overview Services table columns are at `design/mock/src/observe/Overview.svelte:137-150`;
  - the mock's Query examples use `approx_percentile_cont(duration_nano, 0.95)` (`design/mock/src/query-examples.js:29`).

## 5a. PR review work: current status (facts only, verified 2026-11-27)

The PR page's mock is `changes/active/verification-workflow-ui/design/mock/src/PullPage.svelte`, with `RepoDetail.svelte` and `Repositories.svelte`.

Approved scope:
- `implementation-plan.md:544`: the 2026-11-26 ruling approving `changes/active/verification-workflow-ui/review/diag-pr-verification/proposal-r2.md`. Its "one joined Bifrost query" clause is superseded by A1/A5.
- The eight deviation items in `changes/active/verification-workflow-ui/review/diag-pr-reviews-bugs/proposal.md`.
- The older FIND-8 column/index ruling is superseded by the resumed-design update above; waiting inside the admission transaction remains rejected.

### On the change branch (`bce7e1c5a`)
- None of the PR-REVIEWS work is present: no `bifrost.github` namespace, no `pull_request_reviews` table, no Oracle fixes.
- The PR page is the older verification-workflow-ui version. It reads PR history from verification inputs JSON and guesses member windows (`packages/ui/src/lib/observe.ts:1725,1773`). Audit #6 is right.

### On the branch `task/wyrd-ui-refresh/UIPERF-PR-REVIEWS`
The branch head is `b73be90b1`, and its worktree is `../wyrd-ui-refresh-UIPERF-PR-REVIEWS`. It forked from `b6cbc5f3c`; the change branch has moved 26 commits since.

12 commits, none of them merges, oldest last:

| Commit | Files | UI files | What it does |
|---|---|---|---|
| `b73be90b1` | 5 | 0 | Oracle: published files newest first for sorted LIMIT in every session |
| `e7f27ab4d` | 8 | 1 | Native StatementCapture hook; PR page budget pinned at 10 and 10,000 generations |
| `a85e4861d` | 7 | 0 | Oracle: plan scans without reading Parquet footers |
| `90ceacbc9` | 2 | 0 | Evidence record; frozen admission facts in the sorted-limit fixture |
| `d3ccdb82e` | 1 | 1 | UI journey test: every retained generation reachable by page and pin |
| `87d8ff51b` | 19 | 19 | PR page rewrite: provider identity, history paging, pins. Its SQL is the packed `reviewRead` (audit #7) |
| `db7ae8cf5` | 8 | 0 | Freeze title/full name/admission cause; custom-role Repository readers |
| `04f4b1b9b` | 8 | 0 | Fifth sort key; generation tie-break |
| `cbff231b6` | 1 | 0 | Sorted-limit test over thirty retained days |
| `5f7c51896` | 5 | 0 | Oracle: sorted LIMIT through persisted and live sources |
| `ef340bed3` | 4 | 0 | Admit `bifrost.github` to Forge |
| `a1a62551f` | 49 | 18 | The table, admission, staging and an in-progress UI, plus the M1 review record |

A read-only `git merge-tree` of the branch onto `change/wyrd-ui-refresh` conflicts in two files only, both UI:
- `src/lib/ui-pages.test.ts`
- `src/routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+page.server.ts`

All server, storage and architecture files auto-merge. Nothing was merged or changed.

### Review status of the branch
The mid-task review M1 returned FIX_REQUIRED with 11 findings. The records are in the branch worktree, under `changes/active/wyrd-ui-refresh/review/uiperf-pr-reviews-m1/`:
- `verdict.md`
- `findings-validation.md`
- the task record `UIPERF-PR-REVIEWS-M1-complete-pr-review-generations.md:59-85`

Remediation evidence in the task record:
- FIND-1 to 4, 6, 7 and 9 to 11: PASS.
- FIND-5: PASS with limit.
- FIND-8: FAIL, not implemented.

These are the implementer's evidence rows; no re-review has run since. The page-side evidence was recorded against the packed page query from `87d8ff51b`.

### Uncommitted in the branch worktree (FIND-8, half written)
`git diff --stat` shows 5 files, +691/−83:
- `crates/wyrd/wyrd-server/src/components/github/pull_requests.rs`: +124
- `crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs`: +249
- `crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs`: 4 lines changed
- `crates/wyrd/wyrd-server/tests/integration/pg_github_pull_requests.rs`: +382
- `architecture/bifrost-design.md`: 15 lines changed

Also untracked: `crates/wyrd/wyrd-sql/migrations/20261127000000_pull_request_handoff_acknowledged.sql` (33 lines).

The M1 record says the pre-commit Scribe waits were still at `components/github/pull_requests.rs:513-515,574-576`, and `architecture/bifrost-design.md:523` still stated the workaround, when it was written. Whether the uncommitted diff removes them has not been checked. It has not been built or tested.

### Known red tests (oracle lane, not started)
- `published::published_cache_pruning_and_shutdown_are_production_governed`
- `distributed::pg_bifrost_selective_predicate_and_projection_prune_distributed_reads`
- the cancellation phase of `published::footer_read_stall_ends_at_query_deadline`

Their cause has not been diagnosed. Source: STATE.md, UIPERF-PR-REVIEWS.

### Other recorded facts
- The M1 task record (FIND-3 row) notes that no read-time retention horizon is configured, so the history lower bound used was the epoch.
- The r2 draft proposes a disposition per commit (`closeout-proposal-r2/delete-list.md:79-98`) and draft page SQL (`tasks/CLOSE-2-observe-verification.md:205-217`). Neither has been reviewed or ruled on.

### Decisions the maintainer and planner need to make
- How the branch's server/storage work enters the core worktree.
- Apply the current FIND-8 disposition; decide where and when the three red tests are resolved.
- Whether any M1 PASS needs re-proof after the page is rewritten.
- The history lower bound.
- Whether the native StatementCapture hook (`e7f27ab4d`) falls under A6 as a new test harness.

## 6. Open decisions (maintainer to rule; none is decided)

Each lists the question and where to find the evidence. Codex r2's recommendation is given only as a reference point.

1. **The task grouping.** Is the r2 grouping (storage/server, Observe/verification, Cards/settings plus closeout) the right three? Its order is sequential because the later pages consume the first task's verification reads and PR table (`closeout-proposal-r2/proposal.md:30`).
2. **Version ordering for Card version lists and the predecessor lookup** (audit #10). The options:
   - the plain sort given to r3 (section 4), accepting the text-compare ceiling;
   - a parsed prerelease key in the query (r2's draft, judged packed above);
   - a stored precedence column, which needs a migration and A6 approval.

   Evidence: `packages/ui/src/lib/cards.ts:75,430`; `crates/wyrd/wyrd-sql/src/queries/cards/list.rs:117`.
3. **A `failed_requirement_ids` typed list column beside `execution_outputs.output`.**
   - It would let the Verify Failed facet filter before paging.
   - It is new storage, so A6 applies.
   - Missing fact: whether any Variant-to-list cast works in the pinned DataFusion.
   - Existing rows: backfill or not.

   Evidence: `changes/active/verification-workflow-ui/design/mock/src/Verify.svelte:30`; r2 `proposal.md:48-50`.
4. **The Verify execution rows.** Extend the existing `InputResolver` (`crates/wyrd/wyrd-server/src/verification/inputs.rs:277,295`) or write plain SQL in the page. r2 says reuse the reader and add no new API.
5. **Home action detail.** Show the failed requirement and drift score as the mock does (`design/mock/src/pages/Home.svelte:24` vs `src/routes/t/[tenantKey]/+page.svelte:114`), or approve a counts-only deviation.
6. **Model/Data latest drift checks.**
   - r2 proposes: page readers 50 at a time, show the latest report per Verifier/binding/subject, and show 30 reports for a selected check.
   - This replaces the older "global newest 30" ruling in `implementation-plan.md`.
   - Evidence: `design/mock/src/pages/Data.svelte:61`; `src/lib/overview.ts:437,464`.
7. **Service Charts.**
   - Restore the drift chart.
   - Page metric identities and authored panels, 12 at a time.
   - Compute currency totals per currency in SQL; this replaces the earlier permission to sum money in JavaScript.

   Evidence: `ServiceCharts.svelte:169,269`; `src/lib/service-charts.ts:54,95,118`.
8. **The PRINCIPALS half merge.**
   - r2: freeze it untouched; rewrite in core the summary counts, the bounded and redacted issuer and Operator directories, and a grouped Role-holder count.
   - Alternative: abort or clean it up separately.

   Evidence: STATE.md UIPERF-PRINCIPALS; `crates/wyrd/wyrd-sql/src/queries/auth/roles.rs:58`.
9. **Usage's delivery-identity DISTINCT.**
   - The table tells readers to count each delivery once (`crates/vala/vala-bifrost-redux/src/tables/audit/usage_hourly.rs:29`).
   - r2 says this is billing correctness, not the forbidden span dedup, so keep it.
   - Also: viewer reports currently run with elevated rights (`components/usage/service.rs:269`) and should run as the viewer under Q5.
10. **Performance's trace-subsystem qualifier and identity-only reads.** Keep the registered subsystem qualifier (`src/lib/performance.ts:175`)? For trace or execution lookups by id with no trusted time bounds, the choice is between:
    - a bounded identity-only read with a row ceiling plus one and a byte/deadline limit;
    - refusing the read.

    Evidence: `observe.ts:1860`; `execution.ts:103`.
11. **Remaining mock gaps** in the audit's table not covered above. Each needs a match-the-mock or deviation ruling. r2 `findings.md` lists seven.
12. **PR work:** the decisions listed at the end of section 5a.
13. **Detail standard for the three tasks.** What each task must spell out, per mock panel. Section 4, defect 3 lists the missing fields as a starting point. This is the maintainer's call; the orchestrator proposed it and the maintainer did not rule.

## 7. What the fresh session needs to produce (from the maintainer's requests)

1. Every finding (the 28, the mock gaps, and any r1/r2 additions) verified against change-branch file:line, with the final plain SQL and the owning task.
2. The code to delete on the change branch, including tests that assert packing (audit #28). r1 `delete-list.md` X01–X28 and r2 `delete-list.md:1-58` are the inputs.
3. Branch salvage by behavior. r2 `delete-list.md:61-125` is the current draft, and the r1 verdicts it kept:
   - TASK-001: discard everything;
   - TASK-002: keep only `bf04f2c1d`;
   - PR-REVIEWS: keep the Oracle, table and deviation behavior subject to the current FIND-8 disposition; exclude its dedicated acknowledgment/recovery machinery;
   - VERIFY: keep `898907b00`, `3b8435b65` (route only), `175cef55a`, `74f5ecde0`, and `c0656a7c5` and `0ce2116de` selectively; discard `a65c4c49c`;
   - PRINCIPALS: keep `afdca2754`, `bf52bb058` and `c842f26c9` selectively.
4. The order of the three tasks and the closeout checks:
   - fmt, lints, `ui:check`, `codegen:check`, one gate;
   - a browser walk-through against every mock;
   - the maintainer's own `$wyrd-change-review`.
5. The three task packets, in the existing `tasks/*.md` form.
6. Then: finalize `design/closeout.md` (replace section C; fix Q4 per the override; fold in these rulings), revise the spec (REQ-005 and any approved new field) for maintainer approval, and run `$wyrd-plan`.

## 8. Constraints for whoever continues

- Forbidden:
  - pushing;
  - deleting worktrees;
  - `git config`, or setting `GIT_AUTHOR_*` / `GIT_COMMITTER_*`;
  - trailers, links or attribution in commits, PRs or comments;
  - bare `git stash`;
  - committing the maintainer's uncommitted skill edits, or editing skills;
  - printing environment variables.
- Do not auto-run `$wyrd-change-review`.
- No production code changes during design.
- No agent is launched or relaunched, and no brief is changed, without the maintainer's approval of the exact text.
- Present decisions one at a time, each with the standard practice and the evidence.
- When killing a Codex run, match its PID with `pgrep -f '^codex exec …'`. Never `pkill -f` a broad pattern; that killed the orchestrator's shell once.

## 9. How this went wrong (so the next session avoids it)

- **Implementation:**
  - the plan's "combine reads / optimize" rule, the review prompts' "fewest statements", the UIPERF audit records and the packet read tables all rewarded packing;
  - reviews checked budgets and proofs, not mock alignment or plainness.
- **Remediation:** the orchestrator made choices the maintainer did not ask for:
  - it capped the r2 drafts' length, which removed the needed detail;
  - it proposed server metric functions;
  - it accepted parts of the audit without checking them, such as the drift claim;
  - it proposed next steps as if they were decided.
