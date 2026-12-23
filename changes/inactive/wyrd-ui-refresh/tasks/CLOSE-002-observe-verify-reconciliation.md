---
id: CLOSE-002
kind: implementation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 7
obligations: [REQ-001, REQ-005, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-030, REQ-032, REQ-033, REQ-034]
start_after: [CLOSE-001]
review_after: [CLOSE-001]
---

# Reconcile Observe and Verify pages with their approved queries

## Outcome and scope

An engineer investigates telemetry, finds verification work and opens exact
retained evidence through the real UI. Charts, lists and filters use the
approved source populations and bounded queries, with independently usable
sections. For example, Overview's twelve-row Service preview does not cap its
distinct-Service tile, filtering Traces by a child Service still finds its root,
and opening an old PR generation never silently substitutes the latest review.

This task **implements the approved Observe/Verify SQL and page behavior**.
Reconcile the integrated original TASK-002/TASK-003 work, relevant earlier
verification UI and their remediations: retain correct code/tests, apply the
approved simplifications, remove replaced machinery and finish outstanding
integration. Historical PASS records do not prove this reconciled candidate.

Own Overview, Traces/Spans, Logs, Metrics, Dashboards, Verify discovery, execution
inspection and PR review history/members, including their shared loaders,
contracts/catalog projections, host state, necessary existing-owner changes and
focused proof. The [finalized CLOSE-002 design](../design/closeout-002/README.md)
and eight page owners below carry the agreed implementation; do not redesign
their calculations or copy a mock as a substitute for inspecting live code.

RUM Browser performance/sessions/errors, Cards/Service placements, Home,
Settings/Usage/Gateway/administration, Query/platform final reconciliation and
whole-change proof remain CLOSE-003. CLOSE-001 retains its shared foundations.
No requirement-level discovery, failure-ID column, new Failed-cell batch,
PromQL/custom metric function, new member API/table/lifecycle reducer, result
cache, speculative StatStrip rewrite, benchmark or new verification framework.
Preserve exported library behavior and existing execution/PR requirement details.

## Inputs, owners and consumers

UI paths below are relative to `crates/wyrd/wyrd-server/wyrd-ui/`; they identify
existing owners, not a file allowlist. Use `$wyrd-implement` with `$wyrd-ui`.
Other contributors are working in this repository: preserve their edits and
adapt to delivered changes. Do not modify predecessor/source worktrees.

| Existing input/consumer | Agreed implementation owner |
|---|---|
| Canonical spans/logs; `observe/overview`, `observe-host.ts::overviewDashboard`, `observe.ts::overviewQueries/loadObserveOverview` | [Overview SQL](../design/closeout-001-sql/observe/overview.md): ten plain reads, root trends/tiles, entry-span preview, full distinct-Service count, selectors, failures, contextual drill-down and editable dashboard copy. |
| Observe layout, record routes, `observe.ts` list/summary/chart/facet/detail owners | [Traces/Spans SQL](../design/closeout-001-sql/observe/traces.md), [Logs SQL](../design/closeout-001-sql/observe/logs.md): existing keyset paging, separate panel reads, on-open controls and exact identity inspectors. |
| Canonical metric points/series, Observe layout/state, `observe/metrics/+server.ts`, metric/histogram query owners | [Metrics SQL](../design/closeout-001-sql/observe/metrics.md) and its linked `.sql` files: approved calculations, one active view, grouping/cadence controls, native producing datasets and paged points. |
| Existing saved assets/revisions/grants; `dashboards-host.ts`, `observe/dashboards/**`, server `components/analytics/service.rs` and Oracle execution | [Dashboard contract](../design/closeout-001-sql/observe/dashboards.md): existing saved Chart-panel execution and SQL-owned-time correction, preserving typed bindings, viewer authority, pins and bounded fan-out. |
| `schemas.ts::EXECUTIONS`, `verify-host.ts`, `server/support.ts`, Verify route/components | [Shared execution source](../design/closeout-001-sql/verify/README.md), [Verify overview](../design/closeout-001-sql/verify/overview.md): one source with range/ID/binding modes, real cursor pages, Repository facet, separate charts and lazy facets. |
| Existing execution APIs, frozen source IDs, publications/reports/feedback; `execution.ts`, execution URL/schema adapters, `VerificationExecution.svelte` | [Execution contract](../design/closeout-001-sql/verify/execution.md): shared metadata, one page of member summaries, selected-result drift context/history and on-demand inspection/actions. |
| CLOSE-001 flat PR rows and ordinary verification evidence; `observe.ts::loadReviewSets`, `ReviewSets.svelte`, `repositories-host.ts`, PR routes and execution breadcrumbs | [PR contract](../design/closeout-001-sql/verify/pr.md): provider identity, separate P1–P4 reads, pinned history/member pages, frozen labels/header and independent metadata/status/requirement states. |

Keep one shared filter/cursor/query owner and one execution-source calculation.
The existing `plot.ts` renderer groups/formats SQL-produced points; it must not
sum arbitrary samples, rank/fold series or compute histogram statistics. Preserve
explicit SQL-owned Other/ranking and numeric precision/formatting. Open in Query
and saved definitions expose expanded producing SQL and typed binds. Apply the
approved stamped subject-field allowlist correction without adding a new picker.

### Real predecessor dependency

[CLOSE-001](CLOSE-001-server-storage-foundations.md) supplies the adapted flat
`bifrost.github.pull_request_reviews` table/writer, protected Repository-parent
reads, asynchronous recording independent of verification, selected Oracle fixes
and existing StatementCapture/native-test plumbing. Consume its reviewed delivered
output; do not assume its acceptance or import the old nested/packed branch page.
[Execution state](../closeout-001-state.md) owns actual progress, including later
remediation. This dependency does not require redoing its policy/accounting work.

The predecessor explicitly leaves `loadReviewSets` removed-field reads and the
`generation`/`members` UI consumers to CLOSE-002. Reconcile the connected types,
schemas, loaders, routes and components; remove those errors and pass the full
owning UI check without inheriting a predecessor waiver. Planning may be prepared
now; execution follows the approved sequential CLOSE-001 → CLOSE-002 → CLOSE-003
order. Git/worktree/integration and review initiation remain caller-owned.

## Acceptance and execution evidence

Each scenario is coverage, not a separate task or mandatory implementation cycle.
Read the linked owner before changing a query. Reuse earlier task/remediation
proof where it still establishes the current contract. Record retained/adapted/
removed behavior, actual assertion locations, focused commands/results and
material limitations **under these entries**, not in another ledger. Pre-fix
failures are useful when observed; do not manufacture RED for correct behavior.

### 1. Overview reports the selected observed population

Maps: REQ-001/005/030.

Export real telemetry with roots, children, unequal duration/error populations,
multiple Service versions/environments and more than twelve named Services.
Open Overview and change its range/Service/environment. Root totals/trends use
selected root attributes; the preview uses each Service's entry spans, the
approved twelve-row/error-rate order and approximate p95. The full distinct-name
tile exceeds twelve when appropriate and counts a repeated Service name once.
Percentiles pool actual durations, with range-start bins and no healthy-zero
inference from missing observations. Selectors retain their separate population.

Show local denied/failed/empty states and independent completed sections when
one source is held. Preserve six Recent failures, contextual signal links,
GenAI removal and the approved smaller layout; do not restore removed coverage,
Card hydration or UI span dedup. Prove ten analytical reads independent of rows.

Proof: real OTLP → server/Bifrost → shared loader and authenticated browser in
`ui-library.integration.test.ts` / `ui-pages.integration.test.ts`; update existing
Overview fixtures/assertions to these populations and meaningful approximate
accuracy. Native scan/plan and count proof is recorded with this scenario.

Evidence (commits `ddc34f2b0`, `d745f559e`, `c9ad65328`, `8057e654e`;
paths under `crates/wyrd/wyrd-server/wyrd-ui/`):

- **Retained / adapted / removed.**
  - Retained: the root-span tiles and three trends, the entry-span Service
    rows, log totals, six Recent failures, the two whole-range selectors
    (read 201, list 200), contextual Traces/Logs/trace/Service Card links,
    URL state, brushing, Open in Query and `?/save` → `overviewDashboard`
    (its panels carry the chart reads' expanded SQL and typed binds). No
    GenAI tab, coverage prose, Card hydration or UI span dedup was restored.
  - Adapted (`observe.ts::overviewQueries/loadObserveOverview`):
    `approx_percentile_cont` for totals, latency chart and Service p95;
    `date_bin($3::interval, start_time_unix_nano, $1::timestamptz)` for all
    three charts; the Service preview adds `error_rate`, orders by
    `error_rate DESC NULLS LAST` then name/version/environment `ASC NULLS
    LAST`, `LIMIT 12` (`OVERVIEW_SERVICES = 12`; selectors keep
    `OVERVIEW_CHOICES = 200`); a tenth read `count(DISTINCT service_name)`
    over the same entry spans and selection feeds "Traced services".
    `loadObserveOverview` is synchronous and returns each section as its own
    promise, one `executor.run` per read (library hosts keep it).
  - Loading (maintainer decision A, 2026-12-01, `c9ad65328`): the page load
    (`+page.server.ts`) resolves the range and reads no telemetry. The page
    reads each of the ten sections (`OVERVIEW_SECTIONS`) in its own browser
    request to the host route `observe/overview/support/+server.ts`, which
    runs `loadOverviewSection` (the same section table `loadObserveOverview`
    uses) inside the existing `untilDeparted` helper, as `observe/support`
    and `verify/support` do. Each section uses the existing `Streamed` owner:
    a newer selection aborts the superseded request and ignores its answer,
    and `onDestroy` stops all ten. No new mechanism. Each tile, trend, table
    and failure list keeps its own loading, denied/failed (`Not readable`/
    `Unavailable` + code) and empty state; the Service table's empty state
    distinguishes "No traces in this range" from "No service matches these
    filters". The design owner `design/closeout-001-sql/observe/overview.md`
    records the decision in its loading note.
  - 390 px Service names (decision B, `8057e654e`): one line with an
    ellipsis, full name in the link's `title`.
  - `plot.ts::timeSeries`: every row is one point as SQL produced it; the
    per-instant summation, total ranking and "other" tail fold are removed.
    `Chart` still draws the first `MAX_SERIES` and lists the rest to choose;
    Metrics' SQL-owned ranking (`recordedSeries`, `rank <= MAX_SERIES`) is
    unchanged.
  - Removed: page-wide trace denied/error/empty gates and their "Try again"
    banner (sections fail locally; reload reruns), the `truncated` flag and
    its footer, the client-computed Service error rate, the 9-read batch.
- **Unit** (`src/lib/ui-pages.test.ts`; `openOverview` :1895 answers the
  page's own section requests through the route handler): :2000 trend
  layout and Open in Query carrying the approximate SQL and range binds;
  :2034 the page load reads nothing, then ten separate one-request reads,
  one request per named section, all to `observe/overview/support`; a held chart read leaves tiles (`9`, Services `2`),
  rows and failures rendered while the trend shows "Running query", then
  draws on release; logs denied stays local; traces denied shows each trace
  tile/table/failures/chart refused with its code while logs count `1`;
  empty traces show `observe-empty`, `—` requests and a counted `0`
  Services; unmatched selection shows `observe-no-match`; 503 is
  `Unavailable` + code per section. `src/lib/ui-library.test.ts:352`: 21
  series list 21, draw 20, no "other"; duplicate instants are not summed.
- **Native loader** (`src/lib/ui-library.integration.test.ts`): :714
  real OTLP roots+children, retried export, 3 Service versions over 2
  environments: totals `[10, 2, 20, 100]`; range-start buckets; preview
  ordered staging 100% → production 11.11% → inventory 0%; count `2`
  (checkout once), staging `1`, foreign tenant `0`. :768 202 unequal roots
  over three buckets plus 13 worker Services (16 Service versions, 15
  names; `fast` in two versions/environments counted once): preview equals
  the independently sorted top 12; count `15`; staging/service selections
  narrow count and preview together.
- **Approximate accuracy** (:768): populations of ≥20 assert ≤5% relative
  error against exact continuous percentiles; observed max 1.86% (whole
  p50/p95, two bucket p50/p95, Service p95s). Smaller populations (2-root
  bucket, 1-span workers) assert the estimate lies within the population's
  min/max; the 2-root p95 reads 900 against exact 857 (t-digest, expected).
- **Statement counts**: 10 Bifrost `bifrost.query` requests, one wave, at
  10 roots/3 versions and at 202 roots/16 versions, and under selection and
  foreign tenant (:714, :768, unit :2034). Saving a copy reads none.
- **Browser HTTP per selection** (`ui-pages.integration.test.ts:1039`–`:1051`):
  the first visit is 1 document + 10 section requests, one per section; a
  newer selection is 1 `__data.json` + 10 section requests (22 for two
  selections), each carrying the newer selection. The ten run concurrently
  (one wave).
- **Cancellation** (`:1042`–`:1058`, `supportGate` holding the three trend
  reads): a newer Environment selection closes the three superseded
  upstream reads (`['abandoned','abandoned','abandoned']`) while the newer
  tiles read `1`; the newer trends still read "Running query", so old
  answers never replace them; leaving for Verify closes the newer three
  (`abandoned`); Back draws the newer selection.
- **390 px Service names** (`:1082`–`:1085`): at 320–1440 in both modes every
  Service link has one height and its `title` equals the full name; at 390
  long names are cut.
- **Browser** (`src/lib/ui-pages.integration.test.ts:747`): with 13 extra
  worker Services the tile reads `15`, the table lists the 12 expected rows
  in order (staging checkout row `1, 1, 100%, 1 s`); staging narrows tile to
  `1` and table to one row. :923 a `supportGate` holds the three trend reads
  (`^SELECT date_bin`): requests `10`, Services `15`, 12 rows and failures
  render while all three trends show "Running query"; release draws them.
  Save as dashboard, viewer execution, links, denied-logs reader and
  light/dark widths are retained and pass.
- **Native pruning** (`ui-pages.integration.test.ts:5735`, reusing
  `scanWork` over `EXPLAIN ANALYZE`): two batches (alpha/production 01:00,
  beta/staging 04:00) flushed separately. Whole range: all ten reads open 2
  files, one scan each. Range to 02:00: all ten open 1. `service = beta`:
  the eight selected reads open 1 (`required_guarantees=[service_name in
  (beta)]`), the two selectors open 2 by design.
- **Commands:**
  - `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib`:
    198 passed.
  - `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts -t '^Overview '`:
    2 passed (first run failed the 2-root p95 at 5.02%; the assertion was
    narrowed to populations ≥20 as the design requires, not the bound widened).
  - The same with `src/lib/ui-pages.integration.test.ts` and `-t` for
    `^Observe Overview investigates one population and opens each signal with its context$`,
    `the Overview reads prune span and log files`, and the shared-renderer
    regression `^(authenticated logs investigation|a dashboard reads every panel in one execution per range, edits as a draft, merges a stale save and duplicates)$`:
    1, 1, 2 passed.
  - `mise run ui:check`: exit 0, 198 passed, svelte-check 0 errors.
    `git diff --check`: clean. `codegen:check` not applicable (no
    schema/catalog/error change).
  - After decisions A/B: `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t Overview`:
    passed; the native `^Overview ` selection: 2 passed; the Overview
    browser journey: 1 passed (an earlier run failed at a trend asserted
    synchronously after the tiles, since sections now settle independently;
    those checks became polls, no bound widened). `mise run ui:check`:
    exit 0, 197 passed, svelte-check 0 errors.
- **Limitations:**
  - Counts are Bifrost wire statements at the executor. PostgreSQL
    control/auth cost per read and the one browser request per selection
    are now proven under scenario 10.
  - SSR HTML carries section placeholders; values arrive from the ten
    section requests after hydration.

### 2. Traces and Spans keep their different investigation populations

Maps: REQ-001/032.

Seed a trace whose selected Service/WHERE matches only a child, plus roots with
different durations/errors. Traces still finds its retained root; matching-span
charts/totals and root-duration charts/totals show their approved distinct
measurements. Page forward/back through the existing 51/50 cursor owner with
ties/supported sorts; one batch counts only the displayed trace IDs within the
approved summary window. Empty/failed lists issue no summary; a summary failure
preserves readable roots. Spans mode lists matching spans and skips that batch.

The five separate overview aggregates, lazy approximate-trace facets and list
share the resolved range/filters/validated WHERE. Paging reloads list/summary
only; filter changes reset cursors and refresh applicable panels. Opening one
trace/span uses its exact retained identity, not the discovery window, with
the existing 10,000-span/ten-record overflow behavior and no eager row details.
Nonempty Traces costs seven base analytical statements, Spans six, plus opened
facets; exact inspectors are counted separately as the page contract specifies.

Proof: existing signal SDK/native fixture, shared loader and real-browser journey
owners above, including child discovery, tie continuity, independent section
failure and identity-only pruning/overflow. Reuse shared cursor tests once.

Evidence (commits `a50a5cc84`, `f33056fb2`, `180bd7d20`, plus the Logs facet
assertion committed with them; paths under `crates/wyrd/wyrd-server/wyrd-ui/`):

- **Retained / adapted / removed.**
  - Retained: `listQuery`/`loadRecordTable` keyset paging (read 51, show 50,
    cursor = last shown row), `Binds.roots` child discovery, the one
    `countsQuery` summary of displayed trace IDs within ±1 h, the waterfall
    (`max_rows` 10,000) and span detail (`max_rows` 10) identity reads, URL
    state, brushing, Live, Open in Query.
  - Adapted (`packages/ui/src/lib/observe.ts`): `traceOverviewQueries`/
    `loadTraceOverview` run five plain reads (Spans, Errors, Duration charts;
    totals; root durations). Each chart fails alone. Totals use
    `approx_distinct(trace_id)`. `facetQuery` runs one plain query per
    column (`approx_distinct(trace_id)` for traces, `LIMIT 11`).
    `loadFacetRail` runs one read per facet. Host
    (`observe/+layout.svelte`): no facet is open at first. Each opened facet
    is one `ui/load` POST, re-read when the selection changes and aborted
    when superseded. Opened facets outlive a mount, so Back re-reads them.
    `+layout.server.ts` streams support after the list. `server/support.ts`
    reads facets only for Metrics.
  - Root-cause fix: `ui/load/+server.ts` now wraps `loadPanel` in
    `untilDeparted`, so an abandoned facet read stops upstream.
  - Removed: `facetsQuery`/`facetValues` (packed `GROUPING SETS`),
    `executionFacetQuery`, `traceOverviewReads`, and the packed 3-read
    overview.
- **Tests.**
  - Unit: `src/lib/ui-library.test.ts:246` (per-facet reads; a denied rail
    stays local), `:282` (five reads; failed Errors fails alone), `:1499`
    (refused list issues no summary; failed summary keeps rows), `:1751`
    ("Span and error counts unavailable"). `src/lib/ui-pages.test.ts:276`
    is the shared cursor owner (reused once), `:97` (refused WHERE stops
    dependent reads), `:1268` (first HTML streams support, no facet).
  - Native: `ui-library.integration.test.ts:404` (WHERE on a child finds
    its root). `:533`: 52 tied traces whose Service only the children carry.
    Traces pages 50→2→back to the same 50, all 52 distinct. Each summary has
    exactly the displayed IDs (`[2,1]`/`[2,0]`). Spans pages 50+2 with no
    summary. `:562`: statement counts (below). An empty list costs 1.
    Facets: `ui-worker 52` (approx distinct). `:594`: the inspectors, 1
    statement each. Overflow is natively produced: a 10,001-span trace and
    11 copies of one span id each return
    `WYRD_VALA_413_QUERY_RESULT_TOO_LARGE`. The owner guarantee is
    `:244`.
  - Browser (`ui-pages.integration.test.ts`): `:241` keeps rows in the first
    HTML. No facet value exists until `+ Name` opens it, and a value filters.
    `:1238` lifecycle: per population 5 overview + 1 opened-facet statement.
    Paging, sort and columns read nothing else. A superseded or departed
    overview/facet read is closed upstream (`abandoned`). A failed read
    shows each chart's error and the facet's code beside readable rows. Back
    re-reads the opened facet. Live waits. `:965` canvas (both modes and
    widths).
- **Statement counts** (Bifrost statements per board, `:562`):
  - Traces: 7 at 50 rows, 7 at 1 row, 9 with two facets.
  - Spans: 6 at 50 rows, 7 at 1 row with one facet.
  - Inspectors are counted separately at 1 each.
  - Predicate validation is a separate `bifrost.validate_predicate`
    (unit `:97`).
- **Native pruning** (`ui-pages.integration.test.ts:5747`, existing
  `scanWork` + `EXPLAIN ANALYZE`, two batches flushed separately):
  - Whole range: every read opens 2 files.
  - Range to 02:00: every read opens 1.
  - `service = beta`: list, summary, Spans/Errors/totals, facet and Spans
    each open 1. The root list and the two root-duration reads open 3: the
    root scan keeps both time-matching files (approved child discovery) and
    the membership scan opens 1.
  - Waterfall and span detail open 1 file each by identity over the whole
    range.
- **Diagnoses.**
  - *Lifecycle timeout.*
    - Symptom: `:1238` hung awaiting `ended`.
    - Cause: `ui/load` passed `request.signal`, which the Node adapter does
      not abort after the body is read. The held facet read therefore never
      closed.
    - Fix site: `ui/load/+server.ts` now uses the shared `untilDeparted`
      owner. Its other callers (`:334`, `:1173`, `:1299` suites) were rerun
      and pass.
  - *Canvas red.*
    - Symptom: `:1015` got `--series-3` where `--danger` was expected.
    - Cause: `overview.locator('.chart')` matched both the `.panel.chart`
      wrapper and Chart's own `section.chart`. This predates `a50a5cc84`
      (independent diagnostician).
    - Fix: select by role (`getByRole('region')`).
- **Commands** (`mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test <file> -t '<name>'`):
  - `ui-library.integration.test.ts` `^(Traces, Spans and Logs page tied rows|Traces, Spans and Logs read a fixed number|exact trace, span and log inspectors)`: 3 passed.
  - `^(TASK-004: Authorized Observe across hosts$|consolidated Observe bundles)`: 2 passed.
  - `^(TASK-003: Actual four-host foundation proof|card and prompt components use authorized host reads and actions|an exact Verifier definition and where it runs load through every authorized host)$`: 3 passed.
  - `ui-pages.integration.test.ts` `^(authenticated traces and spans|authenticated logs investigation)$`: 2 passed.
  - `^(the Overview, Traces, Spans and Logs reads prune|Observe reads support once per population, stops it when superseded or left, and Live waits for it$|observe boards match approved canvas$)`: the canvas test failed (diagnosed above); 2 passed. After the fix, `^observe boards match approved canvas$`: 1 passed.
  - `mise run ui:check`: exit 0, 198 passed, svelte-check 0 errors.
  - `mise run codegen:check`: exit 0 (`schemas.ts` OWNERSHIP changed; catalog unchanged).
  - `git diff --check`: clean.
- **Limitations.**
  - Opened facets are kept in memory across Back within a session, not in
    the URL. A reload or shared link opens none.
  - On a client navigation, the five overview reads arrive in one `support`
    response, so charts and totals settle together there. In the first HTML
    they stream after the list.
  - Metrics support now issues one read per facet instead of one packed
    read. Scenario 4 owns that budget.
  - Root reads under a Service selection scan every time-matching file for
    roots. This is inherent to approved child discovery.

### 3. Logs stays paged and applies one selection to every open section

Maps: REQ-001/032.

Ingest real logs with tied timestamps, several Services and severity levels.
Navigate the 51/50 cursor list and full stored-record inspector. Apply facets,
WHERE and brushed range: list, severity timeline and every open facet use the
same selection; paging refreshes only the list. Invalid WHERE stops dependent
reads; a denied facet does not replace readable rows/timeline. Preserve stored
record identity, severity meaning, on-demand body/attributes and overflow states.
Two base statements plus one per open facet remain fixed; opening a record adds
only its existing bounded identity read. Closed facets/details do no work.

Proof: existing OTLP signal fixture, shared loader and authenticated Logs browser
journey; retain cursor-owner coverage, and capture real source/predicate costs
and native time/Service pruning rather than pinning SQL packing.

Evidence (same commits and commands as scenario 2; that entry's tests and
diagnoses are shared):

- **Retained / adapted / removed.**
  - Retained: the paged Logs list (51/50), the severity timeline, exact record
    detail (`max_rows` 10) with on-demand body and attributes, Open trace, Wrap
    and Columns.
  - Adapted: Logs facets are closed at first. Opening Severity or Service
    is one plain `ui/load` read. Severity carries `max(severity_number)` for
    its level colour. Open facets re-read with the list and timeline on a
    selection change, not on paging. Under commits `3b114f927`, `3b345ab92`,
    `2d2c1a5ff`, both Logs keyset paging (`TIES.logs = ['wyrd_row_id']`) and
    exact log detail (`detailQuery`, `HostLogKey`, `LogKeySchema`) are keyed on
    `(time_unix_nano, wyrd_row_id)` using the universal non-null server-stamped
    `wyrd_row_id` (`FixedSizeBinary(16)`, UUIDv7), eliminating multi-row detail
    collisions and tie boundary loss across batch-emitted logs.
  - Removed: the packed Logs facet read and the `(observed_time_unix_nano,
    wyrd_request_id)` log tie/detail key.
- **Tests.**
  - Native `ui-library.integration.test.ts:537`: 52 records written at one
    instant page 50→2→back to the same 50, each once.
  - Native `ui-library.integration.test.ts:631`: 120 identical tied log records
    in one OTLP export page forward (50→50→20) and backward to the exact same
    120 distinct `wyrd_row_id`s with zero loss/duplicates; `loadRecordDetail`
    on boundary rows (`0, 49, 50, 99, 100, 119`) returns exactly 1 row each.
  - Native `:566`:
    - Logs costs 2 at 50 rows and 4 at 1 row with two facets open.
    - Severity counts are `INFO 51 9`, `ERROR 1 17`.
    - Under `severity_text = ERROR`, both open facets count only the
      selected record (`ERROR 1 17`, `ui-agent 1`).
  - Native `:598`: the record detail is one identity read. Eleven tied logs in
    one export now receive distinct `wyrd_row_id`s and open 1 row (`:625`–`:628`);
    the 10,001-span trace and 11-copy span identity still prove
    `WYRD_VALA_413_QUERY_RESULT_TOO_LARGE`.
  - Browser `ui-pages.integration.test.ts:447`: `+ Severity`, then ERROR,
    filters the timeline and records. Wrap, Columns, detail (`?log=` carrying
    `{time_unix_nano, wyrd_row_id}` at `:470`) and Open trace are retained. A
    reader with no role sees the denied code.
  - `:1081`: the opened Severity value shows in `--danger`.
  - Invalid WHERE: unit `ui-pages.test.ts:97` (no dependent read).
  - Denied or failed facet stays local: unit `ui-library.test.ts:246`.
    Browser `:1353` shows a failed facet read with its code beside readable
    rows. That is the same host snippet for Logs.
  - Paging reads only the list: `:1238`, same host `populationKey`.
- **Native pruning** (`ui-pages.integration.test.ts:5747`):
  - The list, timeline and Severity facet open 2 files over the whole range,
    1 for a range ending before batch 2, and 1 under `service = beta`.
  - The log detail opens 1 file by identity over the whole range.
- **Limitations.**
  - The Logs browser fixture holds one record, so browser paging is proven
    natively at `:533` and in the Traces lifecycle.
  - The browser has no per-facet denial without a test hook. Permission is
    table-level, so a facet and its list are allowed or denied together. A
    failed facet is shown via the support gate (`:1353`).

### 4. Numeric Metrics executes the approved SQL and controls

Maps: REQ-001/032.

Write gauge, non-monotonic sum, delta and cumulative counter points through
existing metric ingestion with integer precision, multiple meanings/groups,
sparse samples and recorded/unknown resets. Select a metric by name/type/unit
and operate aggregation, grouping/apart, Service/Card filters and WHERE. SQL
produces the approved levels/rates and legend values; renderer shaping preserves
the producing dataset and Open in Query reproduces it. Do not silently drop
unsupported predicates from metadata controls or expose inactive families.

Cumulative charts appear with fallback first, refine through at most two
cadence probes/one affected refresh, and retain the displayed chart while stale
work cancels. Follow the approved step/window/ranking/group rules and limits.
Picker search remains debounced; controls load on open. Recorded points stays
original stored data with real 51/50 cursor paging, not a growing prefix or
browser statistic. Prove cursor ties do not silently lose records.

Proof: existing native metric fixture/comparison artifacts linked by Metrics,
loader tests and browser Metrics journey. Verify the complete composed SQL,
outputs and published/live plans. Use the page's **complete** accounting:
initial `P+1` reads including the rail; cumulative worst case `2P+3`, with
5/7/9 ceilings for ungrouped/grouped/apart, and its separate HTTP/validation/
wave/control costs. These are execution checks, not another calculation approval.

Evidence (commits `50ef03c7f`, `896d4862f`, `4b8a40f53`, `2a1ee0083`,
`aaf40ff94`, `3b114f927`, `3b345ab92`, `2d2c1a5ff`; paths under
`crates/wyrd/wyrd-server/wyrd-ui/`):

- **Retained / adapted / removed.**
  - Retained: exact integer text past 2^53, the Recorded points drawer and
    Columns, every-series labels read once for the plotted ids, group keys read
    on picker open, debounced server rail search, Open in Query over `executed`.
  - Adapted: the rail lists one row per name/type/unit/temporality/monotonic
    and selecting one sets those equalities; gauge, level, delta and counter
    each run their `closeout-001-sql/observe/sql/metrics/*.sql` statement
    (`observe.ts` `numericSelection`/`numericChart`); counters evaluate a
    `generate_series` at `metricResolution` and refine through
    `/observe/metrics?cadence` then `?chart=<s>`; Service/Card choices read
    on focus; recorded points page 51/50 by `(time_unix_nano, wyrd_row_id)`
    (`TIES.metrics = ['wyrd_row_id']`, `HEX` includes `'wyrd_row_id'`).
  - Removed: the shared `metricQueries` window SQL, the packed Metrics facet
    read in `support.ts`, the disabled p90 control, and the lossy
    `same(...)` tie-trimming workaround in `loadRecordTable`.
  - Correction: a Max tie between an integer window and a double window now
    compares exactly (`tie` column beside `text`); the approved
    `gauge-chart.sql` ordering picked `-9007199254740993` over
    `-9007199254740992` (browser `:726` failed before `4b8a40f53`).
- **Tests.**
  - Native `ui-library.integration.test.ts:1114` against independently
    computed values: counter 241 evaluations, 2/s, 1.5/s across the marker,
    reset and decrease cases, exact past 2^60, Latest/Max 3, Mean
    (237·3+4·2.5)/241; gauge exact mean/max; level keeps a null group; delta
    7/60; 21 routes focus to the 10 largest.
  - Statement/wave counts measured there: ungrouped `[1,1]`, grouped `[2,2]`,
    apart `[3,2]`; cadence probe one wave measuring 15 s; a 30 s refresh reads
    step 30/window 120 with the same statement count. Unit
    `ui-pages.test.ts:344` pins 1/2/3 at 1 and 50 groups, one validation
    however many statements follow, refused keys and summaries read nothing;
    `:395` pins resolution, snapping and at most two probes.
  - Page accounting: rail 1 + P initial (`support.ts` reads names only);
    worst cumulative case P + rail + 2 probes + P refresh = 2P+3 (5/7/9).
  - Browser `ui-pages.integration.test.ts:498`: meanings listed apart;
    Service facet one `ui/load` read on focus (`:637`); keys one read on open;
    counter with no samples near the end issues only `cadence`; a 30 s counter
    issues `cadence` then `chart=30`, whose answer has step 150/window 180
    (`:735`); a held refresh released after moving on never replaces the newer
    chart (`:743`); every series, untick, max, `by service_name` (∅ and "not
    set" apart), exact Max (`:726`); points page 50 then the rest through
    Older with Older disabled at the end (`:610`).
  - Host state: `ui-pages.test.ts:220`; cursor validation and binds `:289`.
- **Native pruning** (`ui-pages.integration.test.ts:5943`): every statement
  of counter (ungrouped, grouped, apart), gauge, three histogram views and
  the points list opens 2 files over the whole range, 1 before batch 2 and 1
  under `service_name = beta` (series index scans included).
- **Commands.** `mise exec -- scripts/postgres/with-test-postgres.sh -- env
  WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test
  <file> -t '<name>'` for `TASK-004: Metrics run the approved calculation`,
  `authenticated metrics investigation`, `Metrics reads prune`: each 1
  passed. `pnpm test src/lib/ui-pages.test.ts src/lib/ui-library.test.ts`:
  133 passed. `mise run ui:check` and `mise run codegen:check`: exit 0.
- **Cursor ties (PASS — closed by `wyrd_row_id`, commits `3b114f927`, `3b345ab92`, `2d2c1a5ff`).**
  - Server/Bifrost unit (`vala-bifrost-redux --lib`):
    - `tables/managed_columns.rs:175` (`observation_policy_appends_every_managed_column_in_order`) and `:234` (`is_managed_column_covers_exactly_the_declaration`): 8-column envelope, `wyrd_row_id` non-null `FixedSizeBinary(16)`, reserved, non-correlation.
    - `scribe/execution_lanes.rs:3603` (`stamping_mints_unique_monotonic_row_ids_and_refuses_caller_supplied`): 64 byte-identical rows receive 64 strictly monotonic UUIDv7s; caller-supplied `wyrd_row_id` refused with `ScribeError::InvalidFrame`.
    - `scribe/preprocess.rs:1401` (`logical_identity_ignores_server_receipt_columns_only`): differing `wyrd_row_id` preserves identical `logical_data_identity`.
  - UI unit: `ui-pages.test.ts:289` (`lists sort by a column on the server and page by keyset cursor`) asserts full-page cursor advance on equal timestamps via `wyrd_row_id`.
  - Native OTLP → `WyrdTestServer` + Postgres → `loadRecordTable`: `ui-library.integration.test.ts:631` (`byte-identical metric points and tied log records page forward and backward without loss or duplicates, and each tied log opens one detail row`) ingests 120 byte-identical metric points and 120 tied log records in one export each, pages forward (50→50→20) and backward to the exact same 120 unique `wyrd_row_id`s with zero loss/duplicates, and opens 1 detail row per tied log.
  - Commands & results:
    - `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=tables::managed_columns::tests::observation_policy_appends_every_managed_column_in_order) | test(=tables::managed_columns::tests::is_managed_column_covers_exactly_the_declaration) | test(=tables::gateway::calls::tests::calls_table_is_the_payload_contract_plus_the_managed_envelope) | test(=scribe::execution_lanes::tests::stamping_mints_unique_monotonic_row_ids_and_refuses_caller_supplied) | test(=scribe::preprocess::tests::logical_identity_ignores_server_receipt_columns_only)'`: 5 passed.
    - `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts -t '^(byte-identical metric points and tied log records page forward and backward without loss or duplicates, and each tied log opens one detail row|Traces, Spans and Logs page tied rows fifty at a time, each row once|exact trace, span and log inspectors read one statement by identity and refuse rather than truncate past their ceilings)$'`: 3 passed.
    - `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t '^(authenticated metrics investigation|authenticated logs investigation|the Query workbench browses the schema, runs one profiled query per Run, and reopens its profile)$'`: 3 passed.
    - `mise run fmt`, `mise run lints`, `mise run codegen:check`, `mise run docs:check`, `mise run check:deps`, `mise run ui:check` (197 passed, 0 errors): all exit 0.
    - Envelope/describe_table tests in Rust (`wyrd-ai`, `wyrd-mcp`, `vala-bifrost-redux`), Python (`test_table_configuration_preserves_versions_and_values`), and TS (`register-a-table-from-a-model.test.ts`, 6 tests): all passed.
- **Limitations.** Explicit bounds are part of series identity
  (`crates/vala/vala-bifrost-redux/src/tables/metrics/series.rs:14`), so the
  SQL's unknown-across-layout-change branch cannot be produced through
  ingestion; a layout change is a new series. Refresh re-runs the selection.

### 5. Histograms execute only the selected view, with SQL-owned statistics

Maps: REQ-001/032.

Ingest explicit delta/cumulative histograms covering sparse samples, resets,
bucket-layout changes and approved negative/overflow handling. Open Metrics:
Percentiles is the default, with Mean/p50/p95/p99 from the approved SQL. Switch
to Observation rate or Distribution; each uses its approved calculation and
only the selected view runs. Timelines follow the shared resolution/cadence
bounds; Distribution retains whole-range bars and performs no cadence probes.
Group/apart filters affect selection and the resulting chart, preserving null
identity handling and the approved 301-timestamp/group ceiling and byte bounds.

Open in Query reruns the displayed producing dataset without browser histogram
reduction. Exponential histograms/Summary retain existing inspection/unsupported
chart behavior. No new heatmap/chart family or custom metric function is added.

Proof: extend the same native metric/loader/browser owners, using independently
known expected observations for weighted mean, quantiles and rates. Capture the
active-view/selection/label/cadence costs under Metrics' shared accounting; do not
duplicate the numeric scenario's shared-control/cursor tests.

Evidence (same commits and commands as scenario 4):

- **Retained / adapted / removed.**
  - Retained: exponential histograms and Summary list under Recorded points
    with exact nested counts; no heatmap, PromQL or custom function.
  - Adapted: histograms always select layouts, then run one view —
    Percentiles (default: mean, p50/p95/p99 with `≥` lower-bound text),
    Observation rate or Distribution — from the approved SQL; the view lives in
    the URL (`view=`), never with an aggregation.
  - Removed: browser `histogramWindows` and `bucketPercentile`.
- **Tests.**
  - Native `ui-library.integration.test.ts:1114` (`:1136`–`:1285`): delta
    percentiles and a negative first bound; rate 6/15 and 4/15; Distribution
    `[3,4,3]` in 2 statements with no resolution (no probe); cumulative
    percentiles across a restart, rate totals 8/60; Summary 0 statements.
  - Unit `ui-pages.test.ts:344`: every view costs 2 statements at 1 and 50
    layouts; `:395`: delta and Distribution probe nothing.
  - `ui-library.test.ts:1926`: percentile lines keep typed identity through
    the shared Chart and show the statement's `≥` text.
  - Browser `ui-pages.integration.test.ts:765`–`:799`: Percentiles default
    with four lines and no Metrics request for a delta timeline; Observation
    rate draws its own line and Back keeps the hidden Percentiles line;
    Distribution with every series; Summary shows "Inspect under Recorded
    points".
  - Pruning: the three views in `:5943` (scenario 4).
- **Limitations.** A layout change is a new series (scenario 4), so the
  approved unknown-across-layout branch has no ingest-produced case.

### 6. Overview copies and saved Dashboards retain their real workflows

Maps: REQ-001/005/007/008/009/010/011/030.

Save an Overview selection as an editable Dashboard through the real analytics
API, reopen it as its viewer, edit layout/typed selections, add an existing
pinned Chart and save/share/copy using the existing revision workflow. Source
population and producing SQL/binds survive copying/Open in Query; built-in
Overview is unchanged. Stale save preserves the draft; referenced revisions stay
pinned until explicit update; access/definition does not grant source-data access.
Retain the existing archive/schema-drift behavior and isolate a refused panel.

Reconcile the existing analytics/Oracle owner to approved SQL-owned time: resolve
bindings once, remove blanket per-scan display-range injection, and keep actual
source time/identity predicates in built-in/shared SQL. Update its owning Saved
analytics authority wording to that approved contract. Preserve viewer/source
permissions, exact Service population restrictions, admission and cancellation;
no planner proof framework or claim of automatic custom-SQL time pruning.

Retain at most 24 panels/four concurrent distinct reads with request-local
deduplication and existing complete-result/deadline caps. Changing selection
reruns applicable configured reads; layout-only redraw reuses that execution;
closed editors/hidden panels do not create refresh loops. Verify at most three
unscoped metadata SELECTs at 1/24 panels and the page's full analytical/HTTP
ceilings, including opened pickers/preview/access and refused-execution fallback.

Proof: existing Dashboard browser/SDK-native journeys, Dashboard host tests and
analytics/Oracle owner tests for changed range enforcement. Reuse current revision,
sharing and permission tests; no separate StatStrip or saved-asset framework.

Evidence (commits `467ee5318`, `b69df6410`):

- **Retained / adapted / removed.**
  - Removed: Oracle `restrict_scan_range` (blanket `[from,to)` filter on every
    scan of a chart/panel read, refusal of tables without a time column) and
    its unit test; `AuthorizedQueryContext::range`/`bounded_to`;
    `QueryArguments::range`; the `range` argument of `stream_scoped_query`;
    `OracleTableProvider::time_column`; wire field `ExecutedQuery.range`
    (regenerated `card-types.ts`, authored `.pyi` updated).
  - Adapted: `Analytics::prepare` resolves the range once per execution and
    reaches SQL only through declared `range_start`/`range_end`/`bucket`
    bindings; `wyrd-design.md` § Saved analytics → Execution states the
    SQL-owned-time contract (built-in/shared SQL carries its own time/identity
    predicates; authored SQL is windowed only by its range bindings; no claim
    of automatic custom-SQL pruning).
  - Retained unchanged: population restriction, payload gate, viewer
    authority, admission/cancellation, 30 s deadline / 5000 rows / 4 MiB caps,
    24-panel limit, four concurrent reads, request-local dedup (key is SQL,
    binds, population), pins/revisions/sharing/archive/schema drift, Overview
    Save as dashboard (S1: range/bucket bindings + typed variables; built-in
    Overview SQL already has explicit time predicates, `observe.ts:111`), all
    Dashboard UI/host code.
- **Range enforcement (owner test).** `pg_analytics.rs:1644`
  `a_dashboard_range_reaches_a_chart_only_through_its_range_bindings`: plain
  and CTE charts binding the range count 1 over 15m / 2 over 4d and open one
  file fewer; an unbound chart counts 2/2 and opens the same files (the
  executor adds no window). Replaces the old injection-pinning test.
- **Metadata/analytical ceilings.** `pg_analytics.rs:1032` (StatementLog):
  execute = 3 analytics SELECTs (dashboard, chart pins, query pins) at 1 and
  24 panels and 24 placements of one chart; empty dashboard 1; 24 identical
  panels = 1 Bifrost read. Concurrency cap: `service.rs`
  `panel_reads_never_exceed_the_concurrency_cap`; >24 panels refused:
  `wyrd-spec` `dashboards_are_bounded_read_only_chart_layouts`.
- **Workflows / permissions (reused).** `pg_analytics.rs:208` pins/revisions,
  `:355` sharing never publishes private dependencies, `:531` archive keeps
  pins and grants no data, `:738` panels run independently as the viewer
  (refused panel isolated), `:884` unsaved definitions, `:1590` family charts.
- **Page/HTTP ceilings.** Browser `ui-pages.integration.test.ts:5468`: list =
  1 asset-list call; open = 1 execute, 1 Bifrost read, no `/run`; range change
  = 1 execute/1 read; Edit + picker = 1 chart-list call per page, 0 reads;
  stale save keeps draft; save = PUT + 1 execute; Share opened = 1 access
  call, 0 reads (`:5586`, new); duplicate = copy + 1 execute; unshared
  reader gets 404. Overview copy: `:963` (save, reopen as viewer, edit →
  revision 2, built-in unchanged); `ui-library.integration.test.ts:1024`
  copy carries the executed SQL. Refused-execution fallback (execute + one
  definition GET), typed URL variables: `ui-pages.test.ts:3231`; access and
  picker paging: `:3253`; Save as dashboard posts once, reads no telemetry:
  `:2126`; reuse on redraw, abort, per-panel outcomes, explicit pin update:
  `dashboards-host.test.ts:36`–`:118`. Preview = one `/analytics/execute`
  (shared executor, measured at `ui-pages.integration.test.ts:7142`).
- **Commands.** `mise exec -- scripts/postgres/with-test-postgres.sh -- bash
  -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-server
  --test integration --run-ignored=all -E 'test(=pg_analytics::<name>)|…'"`
  for the eight tests above: 8 passed. `cargo nextest run --locked -p
  wyrd-server --lib -E
  'test(=components::analytics::service::tests::panel_reads_never_exceed_the_concurrency_cap)'`:
  1 passed. UI (`WYRD_UI_INTEGRATION=1`): `ui-pages.integration.test.ts -t
  '^(a dashboard reads every panel in one execution per range, edits as a
  draft, merges a stale save and duplicates|Observe Overview investigates one
  population and opens each signal with its context)$'` 2 passed;
  `ui-library.integration.test.ts -t '^Overview counts each observed root
  once and each Service its own entry spans$'` 1 passed. `mise run fmt`,
  `lints`, `codegen:check`, `docs:check`, `ui:check` (197 passed): exit 0.
- **Limitations.** Custom SQL that binds no range now reads every partition
  its predicates allow (approved contract). The browser journey does not
  grant/revoke through the drawer; grant/revoke call counts are host-tested
  (`ui-pages.test.ts:3283`) and sharing semantics are `pg_analytics.rs:355`.
  No EXPLAIN added: no built-in SQL or metadata read changed.

### 7. Verify discovery finds the same execution population everywhere

Maps: REQ-001/030/033.

Produce direct and queued unfinished/terminal executions through existing owners,
including a retry result that was not checkpoint-selected and Repository subjects
across versions plus another Card kind sharing a name. Browse/filter/group/sort
and page Verify. Status/verdict, both charts and open facets agree with the shared
selected-result source; no-result work remains discoverable and grouping computes
no verdict. Rows use real 51/50 cursor navigation instead of growing-prefix reads.

The main Verify Repository facet uses recorded Repository-family identity before
pagination/aggregation, without provider/registry/PR hydration. Status/Verdict
load initially, other facets on open; filters apply even when their facet closes.
PR-dependent filters/columns use the adapted metadata source only when needed;
denial never silently drops that filter. Filter/range changes reset pagination
and refresh applicable panels; paging reloads only the list. Keep existing names
through one bounded lookup, independent sections and stale-response cancellation.

Proof: existing shared execution/Verify loader and real browser/native owners,
using actual checkpoint evidence and custom-role/foreign-source refusals. Prove
five default/twelve all-nine-open Bifrost statements at 1/50 rows, with at most
one separately counted Card lookup. Keep ordinary failed-verdict filtering;
assert no requirement-discovery field/facet/output batch was introduced.

Evidence (commits `c2fc6c2e8`, `101a01bcb`, `e0b723b96`, `f6770645f`, `ced0ba006`, `84f8d4c58`; paths under
`crates/wyrd/wyrd-server/wyrd-ui/`):

- **Retained / adapted / removed.**
  - Retained: the one shared source `schemas.ts::executionSource` (status
    from the latest `status` event, result from the latest `checkpoint`,
    direct results apart) with its range mode `EXECUTIONS` and ID mode
    `executionsById`. Also retained: ordinary status/verdict/Verifier/Card/
    Service/Run/session filters, grouping without a computed verdict, one
    bounded `cards.lookup` per read, `Streamed` support with stale-response
    abort, and the `loadExecutionDiscovery` library export (it now composes
    `loadFacetRail` and `loadExecutionCharts`).
  - Adapted:
    - The source adds a binding mode `executionsOfBinding` and the columns
      `repository` (`CASE WHEN subject_kind = 'Repository' THEN
      subject_name END`), `started_at`, `ended_at`, `window_start` and
      `window_end`.
    - PR columns come from `withReviews`, a left join of
      `bifrost.github.pull_request_reviews` on `execution_id` and
      `verifier_card_uid`. `observe.ts::sourceOf` applies it only when a
      shown, filtered, sorted, grouped or faceted column is in
      `REVIEW_COLUMNS`.
    - Verify (`verify-host.ts::verifyInputs`, `server/support.ts::verifySupport`,
      `verify/+page.server.ts`, `verify/support/+server.ts`,
      `verify/+page.svelte`): nine facets in rail order (`VERIFY_FACETS`,
      Repository after Verifier). Status and Verdict load first; each other
      facet is one FacetRail read on open, and its failure is shown beside
      its own toggle. The list pages with 51/50 cursors through
      `record.page`. Grouping adds its column. Charts bin with
      `date_bin(…, recorded_at, $1::timestamptz)`.
    - Repository activity (`repositories-host.ts::activityWhere`) filters
      `repository = name`.
    - The open item from scenario 9 is resolved: `RecordTable.openPull` sends
      the review row's `pr_repository`, `pr_number`, `pr_host`,
      `pr_repository_id` and the exact `review_set` generation. A row with
      no review record has no pin; no generation is invented.
  - Removed: the `shown` growing-prefix list (`VERIFY_PAGE`, `VERIFY_MOST`,
    `readShown`, "Show N more" on Verify) and the PR JSON columns from the
    execution source.
  - Mechanical deviation: a facet opens through the existing
    `verify/support?facets=<column>&charts=0` route rather than `ui/load`,
    because the Verifier facet needs its label lookup. No endpoint was added.
- **Unit tier** (`src/lib/ui-pages.test.ts`):
  - :933: list keys; PR join only when named (shown column, filter, facet);
    `PULL_LINK` columns; Repository facet/filter bind `repository` with no
    join; both charts anchor at `$1`.
  - :1010: **5 Bifrost + 1 `cards.lookup` on first load; 12 + 1 with all
    nine facets open** (data request list + support with nine facets and
    two charts), identical at 1 and 50 rows.
  - :1041: Status/Verdict rail; seven toggles in approved order with no
    requirement facet; opening Verifier reads only `verifier_card_uid`;
    refused Run shown in place while others stay counted; closing drops
    counts; 5 statements per population; Older gives `after` =
    `[recorded_at, e49]`; that page binds the cursor with `LIMIT 51`;
    facet values reset the cursor; refusals end at 5 reads.
  - :1227: cursor/sort/group navigation reads only the list; support
    ignores list choices.
  - :1410 Repository activity binds `repository = $3`; :1833 activity link
    carries host, repository id and generation.
  - `src/lib/ui-library.test.ts:4722`: `pull_request.open` carries provider
    identity and generation.
- **Native, Node and MCP** (`src/lib/ui-library.integration.test.ts`):
  - :1689: facets, charts and cursor pages count one population (direct,
    queued/pending/running, cancelled, session, drift); Repository facet is
    all null for non-Repository subjects; range-anchored bins sit on
    whole buckets from `from` and keep the audited per-series totals;
    foreign tenant empty; `verifier:read` refused per panel (5 reads).
  - :2088: three PR executions across two Repository Card versions all have
    `repository = api`, PR label, `pr_host`, `pr_repository_id = '1'`,
    `pr_number = 7` and a generation; the Repository filter returns them;
    the Repository facet counts `[api, 3]` without reading reviews; a PR
    filter finds the same 3. Then a Service Card also named `api` records
    a direct execution: it lists with `repository = null`; the Repository
    filter still returns the 3 and the facet's non-null rows stay `[api, 3]`,
    while `subject_name = api` returns 4. A custom role (`putRole` Card
    read) at the Repository `api` family lists the 3 with a PR filter and
    the 3, not 4, under `subject_name = api`; its Verifier and PR facets
    count 3 while its Verifier names are refused (no label), and the chart
    stays readable. A custom `verifier:read` role gets `denied` for the
    PR-filtered list and facet, never the unfiltered population.
- **Browser** (`src/lib/ui-pages.integration.test.ts`):
  - :2178: Status/Verdict on load and Verifier on open, with one lookup per
    read and none of 201 unrelated Verifiers. Older shows 7; Newer returns
    the same 50; filters drop the cursor. Paging/sort/group read no
    support. One support read holds 4 statements; superseded/left reads
    are abandoned; Back restores scroll.
  - :2758 Repository activity → Verify `repository` filter; :3375 activity
    opens `pulls/7?host=…&repository_id=1&set=<generation>`.
- **Commands:**
  - `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib`:
    198 passed.
  - `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts -t '<name>'`
    for :2088, then for :1520|:1689|`a session judgment cites an exact trace`:
    1 passed; 3 passed.
  - The same with `src/lib/ui-pages.integration.test.ts` for :2178|`Observe
    reads support once per population`, :2082|:2758, and :3375|`a pinned
    earlier review set member keeps`: 2, 3 (one rerun after a test race,
    below), 2 passed.
  - :2088 again after `f6770645f`; `ui-pages.integration.test.ts -t
    'prunes retained execution input files'` after `84f8d4c58`: 1 passed
    each.
  - `mise run ui:check`: exit 0, 198 passed, svelte-check 0 errors.
  - `mise run codegen:check`: exit 0. `git diff --check`: clean.
- **Diagnosis (test, not product):** the first browser run compared page 1
  captured before Verifier names streamed in with the Newer page after.
  Cause: capture raced the label lookup. Fix site: the test waits for a
  name before capturing.
- **Supporting gate:** `supportGate` now classifies Verify's facet and chart
  statements (`^SELECT \w+ AS value, count`, `^SELECT date_bin`,
  `^WITH counts AS`) as support, matching the unit `supporting` predicate.
- **Pruning** (`ui-pages.integration.test.ts`, `the Verify range read
  prunes retained execution input files by time`, reusing the Gateway
  test's `scanWork` over `EXPLAIN ANALYZE`): two batches (direct + queued)
  flushed to separate files. The real list statement over the whole range
  opens 2 `execution_inputs` files and lists 4; a range ending between the
  batches opens 1 and lists the first batch's 2. Measured in the same plans:
  events/results in the early range report `files_ranges_pruned_statistics
  2 total → 1 matched` (join dynamic filter); they are unbounded above by
  design. The ID-mode read (`executionsById`) of one execution reads
  `2 total → 2 matched` on inputs and results: no identity pruning, because
  queued execution IDs are not time-ordered (e.g. `44f04389-…` beside direct
  `01a232b0-…`), so per-file min/max ranges overlap. Not pinned as a test.
- **Limitations:**
  - These reads are Bifrost (DataFusion over Iceberg) requests, not
    PostgreSQL. `StatementCapture` counts PostgreSQL statements, so counts
    are wire `bifrost.query` statements at the executor.
  - Retry result not checkpoint-selected: PASS by the writer's idempotent
    result (maintainer, 2026-12-01: test shared machinery once, at its owner).
    A retry reuses the accepted result instead of writing a competing one:
    `RunState::select` returns the accepted selection on reclaim, proven by
    `crates/wyrd/wyrd-server/tests/integration/pg_durable_verifier_work.rs::terminal_selection_and_inspection_use_run_state`;
    `runner.rs::conclude` persists the selection before `deliver`, and every
    delivery writes `build_as(selected.result_id)`. Direct work has no
    checkpoint; client writes to `bifrost.verification.results` are refused
    (`gate::record_write_verdict`, `ReservedBuiltinWriteDenied`). Verify
    therefore adds no unselected-retry fixture or test-only write hook; its
    approved checkpoint join reads the accepted result. Task wording note:
    the scenario's "retry result that was not checkpoint-selected" names a
    state the writer makes unreachable; the property is owned and proven there.
  - Reading `pull_request_reviews` is admitted by the same execution read
    as the verification tables
    (`oracle::execution_read_admits_only_managed_verification_tables`), so a
    refusal of the PR join alone is unreachable; a refusal refuses the whole
    statement.
  - Per-facet abort on close, on population change and on leaving: now
    asserted under scenario 10 (`ui-pages.integration.test.ts:2685`).

### 8. Exact execution inspection stays bounded and selected-result correct

Maps: REQ-001/034.

Open a completed execution, unfinished execution and an execution with a frozen
session source exceeding fifty IDs. Existing server inspection owns status/result;
completed normal loads avoid eager history/details/publications. Reuse completed
Verifier/subject references; unfinished metadata is one shared read. The session
input pages fifty recorded IDs in source order, hydrated with one identity-mode
summary query, not fifty full inspections or unbounded unhydrated rows.

Select ordinary input, drift requirement, step/output/report and report finding.
Read only the selected recorded material. Drift context/history use the accepted
result and selected finish cutoff/30-execution bound, never newest-produced or
JSON-text inference. Keep existing 200-entry list cursors, 65,536-byte previews,
download, cancel/approval/feedback actions, definition-denial fallback and content
permissions. Missing evidence remains unavailable; inspection never reruns work.
Count automatically selected failed-drift context separately from normal load.

Proof: existing execution/publication/report/session browser and multi-host native
journeys plus changed loader tests. Capture the page's per-selection/UI-operation
ceilings and endpoint-internal SQL separately; preserve existing server-owned
actions rather than rebuilding their workflow or adding a member API.

Evidence (commits `c2fc6c2e8`, `101a01bcb`, `e0b723b96`, `f11d5a82e`;
paths under `crates/wyrd/wyrd-server/wyrd-ui/` unless rooted):

- **Retained / adapted / removed.**
  - Retained: server-owned status/result through `verification.get_execution`,
    completed loads reusing recorded Verifier/subject references (only
    `cards.get_by_ref`), the shared unfinished `VERIFIER_UID` read, 200-entry
    invocation/publication/feedback cursors, the 65,536-byte preview,
    download, cancel/approval/feedback actions, definition-denial fallback
    and content permissions. The scenario-9 `REVIEW` read is kept.
  - Adapted (`packages/ui/src/lib/execution.ts`,
    `components/VerificationExecution.svelte`, `schemas.ts`,
    `verify-host.ts`):
    - Session members are `SessionMembers {offset, total, page, problem?}`:
      fifty recorded IDs from `members` (a multiple of 50 in URL state and
      the `execution.page` intent). One `executionsById` summary query
      returns their status and verdict. On failure the IDs stay listed with
      the problem. A missing row reads "no retained execution". A pager is
      shown past fifty.
    - Drift context reads `binding_id, result_id, windows, ended_at` from the
      ID-mode source, so it uses the accepted result. History uses the
      binding-mode source joined to `execution_outputs`, with `result_id IS
      NOT NULL AND ended_at <= $2`, ordered `ended_at DESC, execution_id`,
      `LIMIT 30`. It reads `output -> 'requirements'`, never JSON text.
  - Removed: one `verification.get_execution` per member, and the
    `results`-table drift reads.
- **Unit tier** (`src/lib/ui-library.test.ts`):
  - :3002, 3-member session: 1 `get_execution` plus 1 query binding the 3
    IDs. 120-member source at offsets 0, 50 and 100: one query per page
    binding exactly that page's IDs, `offset`/`total` correct. Drift: 2
    statements with binds `[exec_drift]`/1 and `[bind_01, cutoff]`/30,
    history oldest first.
  - :3456: members render with status/verdict and "no retained execution";
    `start="51"`, "Members 51–100 of 120"; Next/Previous emit
    `execution.page {members: 100 | 0}` and validate.
  - `src/lib/ui-pages.test.ts:649`: execution URL state round-trips
    `members` (offset 0 writes none).
- **Native, Node and MCP** (`src/lib/ui-library.integration.test.ts:1520`):
  - A 55-turn session pages `[0, 50]` then `[50, 55]` in source order, each
    member `completed/passed`. Each page costs **1 `bifrost.query` and 1
    `get_execution`** (at 50 and 5 members).
  - A later turn does not change the pinned 55.
  - Drift history is `[drifted]`, then `[drifted, second]` after a second
    window, and the first window's history stays unchanged.
  - Completed loads read `get_execution, cards.get_by_ref` only (:1689).
  - A foreign tenant gets 404; `executions:read` gets the definition denied
    and keeps status.
- **Browser** (`src/lib/ui-pages.integration.test.ts:2082`): session
  members in recorded order; open a member and Back keeps the selection.
- **Commands:** see scenario 7 (same unit, native and browser runs).
- **Statement counts:**

  | Selection | Statements |
  |---|---|
  | Member page | 1 Bifrost (at 3, 5, 50 and 120-of-page members) |
  | Drift context (separate from normal load) | 2 Bifrost, whatever the history length (1, 2 or 4 points) |
  | Completed normal load | 0 Bifrost |
  | `GET /v1/verification/executions/{id}` endpoint SQL | first read 6 PostgreSQL (authorization snapshot, `COMMIT`, execution row, `operator_dispatches`, system principal, `COMMIT`); later reads 4 at 1 member and 4 at 50 members |

- **Endpoint-internal SQL** (decision D, `f11d5a82e`,
  `crates/wyrd/wyrd-testing/tests/bifrost/server/verification_runtime.rs:8284`,
  the existing `StatementCapture` over one caller span around the
  in-process route): the `support` Service runs a 1-turn and a 50-turn
  session through the production runtime; each session execution lists
  exactly its own turns; the 50-member read runs as many statements as the
  second 1-member read (4) and none the first read (6) did not. Command:
  `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server --run-ignored=all -E 'test(=verification_runtime::an_execution_read_runs_the_same_postgres_statements_at_one_and_fifty_members)'"`:
  1 passed. `mise run fmt`, `mise run lints`: exit 0.

- **Limitations:**
  - The execution-page browser journey uses the 3-turn session; paging past
    fifty is proven natively and in the component, not by browser clicks.
  - The scenario-9 `REVIEW` read still runs beside status on a completed
    PR execution; it does not gate rendering.
  - The endpoint capture uses a `WyrdTestServer` (the cluster installs its
    own global subscriber, which `StatementCapture` cannot share).

### 9. The PR UI consumes CLOSE-001's flat source and exact pins

Maps: REQ-001/030/034.

Through existing GitHub/admission fixture owners, produce real flat PR generations
and ordinary verification outcomes using the delivered predecessor writer. Open
the PR UI through Verify/execution navigation. Read P1 history, P2 member/header,
P3 batched shared execution summaries and P4 selected recorded requirements. Frozen
provider identity/title/cause/Verifier refs drive display without live hydration,
execution-input JSON reconstruction, guessed milliseconds or per-member status calls.

Page beyond fifty history generations/members with equal-time ties; every retained
page is reachable and an exact old generation opens outside the visible history
page. History paging preserves selection; member paging retains the generation.
A missing pin remains missing, not latest. Missing execution evidence, admission
refusal, lifecycle and verdict remain distinct; output denial preserves readable
status/verdict. No combined review verdict or metadata prerequisite for execution.
Existing authorization prevents another Repository/tenant from leaking into rows.

Proof: adapt existing PR native/browser history/member scenarios against actual
predecessor output and its StatementCapture bridge. After separately accounting
provider identity resolution, prove at most four statements/four dependent waves
for an initial latest page, P2–P4 only for member continuation and P1 only for
history continuation, at 1/50 displayed members. Reconcile all removed-field
consumers and verify `ui:check` without the predecessor's UI waiver.

Evidence (commits `bc0ea100a`, `a0feaf7bb`, `562b46a8b`; paths under
`crates/wyrd/wyrd-server/wyrd-ui/`):

- **Retained / adapted / removed.** The approved P1–P4 SQL in
  `packages/ui/src/lib/observe.ts` (`loadReviewHistory`, `loadReview`,
  `loadReviewSets`) replaces the `execution_inputs` JSON set read. Retained:
  the generation pin `?set=`, the "earlier review" banner, per-member
  status/verdict, and no combined verdict. Adapted:
  - `ReviewSetsInput` takes the provider identity (`host`, `repository_id`,
    `number`) plus the `history`/`members` cursors (`schemas.ts`,
    `catalog.json`).
  - `execution.ts` gives the execution page `review {repository, generation}`
    from the flat row. This replaces the removed `pull_request.generation`/
    `members` and fixes the `VerificationExecution.svelte` `'generation'`
    type error. No compatibility field was added.
  - The route is split in two. `pulls/[number]/+layout.server.ts` runs P1;
    `+page.server.ts` runs P2–P4 and calls `parent()` only when no pin is set.
  - Name-only links resolve through the Repository Card in
    `repositories-host.ts` and redirect with a 307; an unreadable Repository
    shows `WYRD_SPEC_404_NOT_FOUND`.

  Removed: `sets`, `current`, `complete`, `retained`, `members[]` JSON and
  `pull_request.generation`.
- **Unit tier** (`src/lib/ui-library.test.ts`):
  - :4450: 4 statements in 4 waves at 1 and at 50 members, and P1 binds only
    the provider identity. A pin takes 3 waves (P1 beside P2). Member
    continuation reads P2–P4 only, in 3 waves. History continuation reads P1
    only, in 1 wave.
  - :4485: 51 generations with an equal-`observed_at` tie and 51 members with
    an equal Verifier name. Every row is reached once, and history and member
    cursors keep each other.
  - :4510: admission refused or reserved, missing execution, lifecycle and
    verdict stay distinct; P3 matches only its own Verifier.
  - :4561: a pin is exact; a missing pin stays missing; output denial keeps
    status and verdict.
  - :4590 and :4664: rendering, with no combined verdict.
  - :4704 and :4729: navigation from the executions list and from an
    execution.
- **Pages** (`src/lib/ui-pages.test.ts`): :1684 covers latest, pin, both
  cursors in the URL and opening a member; :1765 covers Repository/Verify/
  execution navigation.
- **Real server, Node and MCP hosts** (`src/lib/ui-library.integration.test.ts`,
  using the CLOSE-001 writer through `GithubConnection.reviewPullRequest`):
  - :2436: the latest page is `[[P1],[P2],[P3],[P4]]` at 2 members.
  - :2625: 50 single-member generations plus one with 51 members.
    - History: page 1 is the 50 newest; P1-only continuation reaches the
      oldest.
    - Latest page: 4 statements in 4 waves with 50 members shown.
    - Member continuation: P2 and P3 (P4 when results exist), no P1, with the
      generation retained.
    - The oldest generation opens exactly while history shows the newest.
    - A one-member PR #8 also reads 4 statements in 4 waves.
  - :2552: newest, pinned and missing pin.
  - :2723: deleted policy/Verifier keeps frozen refs.
  - :3146: a Repository grant does not leak another Repository.
  - :3239 and :3445: delivery is kept apart from the verdict.
- **Browser** (`src/lib/ui-pages.integration.test.ts`):
  - :3220: an execution leads to its review by provider identity.
  - :3367: an unreadable Repository shows `WYRD_SPEC_404_NOT_FOUND`.
  - :3749: a name-only link resolves once, and the pin survives reload.
- **Commands:**
  - `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-library.test.ts src/lib/ui-pages.test.ts`:
    134 passed.
  - `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test <file> -t '<name>'`
    for the six TASK-005/007 native tests: 6 passed.
  - The same command with `-t '^every page of more than fifty reviews'`:
    1 passed.
  - The same command for the three browser tests: passed, after
    `cargo build --locked -p wyrd-cli --bin wyrd` and `mise run py:setup`
    refreshed stale local artifacts.
  - `mise run ui:check`: 198 passed, svelte-check 0 errors.
  - `mise run codegen:check`: exit 0.
  - `git diff --check`: clean.
- **Limitations:**
  - The real writer cannot produce equal-`observed_at` generations, so ties
    are proven at unit tier against the same continuation predicate the real
    Oracle executes.
  - Refused admission and output denial are proven at unit and host-fixture
    tier, not against the server.
  - Tenant isolation relies on Oracle scoping; only isolation between
    Repositories is exercised.
  - TypeScript has no StatementCapture bridge, so counts are wire
    `bifrost.query` statements and executor waves (deviation from the
    named bridge). The PostgreSQL control/permission cost of each such read
    is proven not to grow with rows at the shared HTTP read owner
    (scenario 10, `query.rs:2382`).
  - Identity resolution (`cards.list` plus `cards.get_by_ref`) is counted
    apart.
  - Keeping the P1 layout data when only `set` or `members` changes rests on
    SvelteKit's per-node dependency tracking. It is not asserted, because that
    would pin SvelteKit's internal `x-sveltekit-invalidated` encoding. During
    development, the hover preload was observed to rerun only the page node.
  - Open for scenario 7: the Verify/Repository activity `review_set` column is
    null after CLOSE-001, so activity rows open name-only links that resolve
    to the latest review rather than an exact pin. Resolved under scenario 7:
    rows now link by provider identity with the review record's generation.

### 10. Connected navigation, rendering and source proof survive simplification

Maps: REQ-001/030/032/033/034; repository read/journey rules.

Using the actual loader/browser paths exercised above, hold one section while
another completes, then change filters/leave the page. Working sections remain
usable, obsolete reads cancel and stale values never replace a newer selection.
Verify one representative internal-link hover → navigation: list render performs
no per-row detail reads, hovering loads that exact destination, and clicking
reuses the valid framework preload without a duplicate application fetch.

Compare affected pages in light/dark and the spec's narrow/desktop widths against
their approved composition and later page amendments. Controls are keyboard-usable,
dense regions scroll locally and agreed actions work. Record actual remaining
differences; no fresh page design/vendor research or mock-only backend assumptions.
Preserve supported Node/MCP App/other existing library host consumers for shared
changes; add no new shipped surface to satisfy this task.

Record real HTTP, analytical/control/permission statements and sequential waves
for changed reads at two sizes in their scenarios. Existing StatementCapture and
native EXPLAIN fixtures must show intended PostgreSQL access and relevant Bifrost
published/live time/identity pruning; retain explicit identity-only exceptions
instead of inventing time windows. Analytical sorts are allowed. Output LIMIT,
RUM proof and source inspection alone establish no pruning/runtime correctness.
Replace obsolete packing/string-shape assertions, preserving meaningful behavior
and parameterization/budget checks. Reuse this shared proof rather than creating
a second scenario/obligation matrix or another harness.

Evidence (commits `17f49c289`, `4f0843d94`, `b99790614`, `23085fcab`,
`c9ad65328`, `8057e654e`, `20431796e`, `f11d5a82e`; paths under
`crates/wyrd/wyrd-server/wyrd-ui/` unless rooted):

- **Maintainer decisions (2026-12-01).**
  - A. Move Overview's ten section reads off the streamed `+page.server.ts`
    promises onto the existing browser-called, abortable route pattern
    (`support` / `ui/load` with the existing stop-on-departure helper);
    reuse that pattern and helper, build no new mechanism. Keep the ten
    approved queries and their statement count; keep section independence
    (each section its own loading/denied/failed/empty state, a held section
    does not block others); keep the layout, contextual links and Save as
    dashboard. Prove that a superseded selection and leaving the page abort
    the in-flight Overview reads on the server, that stale values never
    replace a newer selection, and the per-selection HTTP request count.
    Update the S1 evidence and the design owner's loading note. Done:
    `c9ad65328`, scenario 1.
  - B. Keep the S1 approved contract as built: no restored description
    line, no Error logs or Last signal columns, no Metrics link, same tile
    label, same range line, same selector placement. Fix only the long
    Service name wrapping to three lines at 390 px (truncate, with the full
    name available). Record a ruling for each listed difference. Done:
    `8057e654e`, rulings below.
  - C. At 390 px the Verify table scrolls horizontally in a labeled local
    scroll region instead of squeezing its columns; the PR members table
    must not be cut off (same treatment). Done: `8057e654e`.
  - D. Add a keyboard-reach assertion for the affected pages' primary
    controls (filters, facet toggles, paging, row links) in the browser
    journeys (`20431796e`); add S8's StatementCapture for the
    `get_execution` endpoint's own SQL at two sizes (`f11d5a82e`).

- **Section isolation and supersession.**
  - Already covered and cited once: Traces/Spans/Logs support (scenario 2,
    `ui-pages.integration.test.ts:1322`: held overview/facets keep the list
    usable, superseded and departed reads `abandoned`, body- and head-held);
    Verify support (`:2331`, same proof for the support read); Metrics held
    refresh never replaces a newer chart (scenario 4); Dashboard abort/reuse
    (`dashboards-host.test.ts`).
  - Added, Verify per-facet reads (`:2685`, closes scenario 7's open item): an
    opened Verifier facet's held read is `abandoned` when the facet closes,
    when a Status value changes the population and when the page is left;
    the 50-row list stays usable throughout.
  - Added, Overview (`:1039`–`:1058`, decision A): with the three trend
    reads held, the tiles, Services and failures render; changing
    Environment shows the newer tiles (`1`) and closes the three superseded
    upstream reads (`abandoned`); the newer trends still read "Running
    query", so old answers never replace them; leaving closes the newer
    three (`abandoned`); Back draws the newer selection. Per selection: 1
    document/`__data.json` + 10 section requests (scenario 1). Before
    decision A the streamed load left them `open` (observed RED `expected
    ['open','open','open'] to deeply equal ['abandoned',…]`), because the
    SvelteKit client never aborts a superseded or left `__data.json` stream.
- **Hover → navigation** (`:3461`, PR page → member execution): after the
  PR page renders, no browser request targets any `/verify/executions/`
  page; hovering the member link issues exactly one request for that exact
  execution; clicking it navigates and renders the completed execution with
  no further request (count stays 1). Counted as observable browser
  requests, no framework header. Server-side, the list's own reads are P1–P4
  with no per-member detail read at 1 and 50 members (scenario 9).
- **Read costs.**
  - PostgreSQL control/permission per analytical read (new
    `crates/wyrd/wyrd-testing/tests/bifrost/server/query.rs:2382`,
    StatementCapture over one caller span around `POST /v1/query`): the first
    read runs the authorization snapshot (`wyrd.auth_authorization_revisions`
    …), `COMMIT` and one `vala.oracle_read_table_cut`; later reads at 1 and 50
    rows ran none (asserted: never more than, nor other than, the first
    read's). Page control cost is therefore bounded by its read count,
    independent of rows. Every Observe/Verify/PR page cost in scenarios 1–9
    is in `bifrost.query` reads, so this applies to each.
  - Browser HTTP: Overview 1 document/data request + 10 section requests
    per selection (scenario 1); Traces/Spans/
    Logs list + 1 `support` + 1 `ui/load` per opened facet (scenario 2);
    Verify list + 1 `support` + 1 per opened facet (scenario 7); Dashboards
    (scenario 6); PR 1 navigation request (above).
  - Waves: Overview one wave of ten (scenario 1); PR 4 waves (scenario 9);
    Metrics `[1,1]/[2,2]/[3,2]` (scenario 4).
  - Native pruning/EXPLAIN: scenarios 1–4 and 7 (time, Service, identity;
    the Verify ID-mode identity-only exception retained, scenario 7).
  - Endpoint-internal SQL of `GET /v1/verification/executions/{id}`: 6
    PostgreSQL statements on the first read, then 4 at 1 and at 50 members
    (scenario 8, decision D). `cards.lookup` has its own StatementCapture
    owner in `crates/wyrd/wyrd-sql/src/queries/cards/lookup.rs`.
  - Packing assertions: no packed Observe/Verify/PR shape assertion remains
    in the touched owners. Remaining `GROUPING SETS` string checks belong to
    StatStrip, Gateway and Home (CLOSE-003 / out of scope); the
    `supporting`/`supportGate` classifiers still list `GROUPING SETS` for
    Home's reads and are not assertions.
- **Visual** (mock `selfcheck.mjs --shots`: `ok`; production captures with
  `WYRD_UI_CAPTURE_DIR` from the six browser tests below). Only Overview has
  an approved mock in this change; Traces/Logs/Metrics compare through the
  canvas test; Verify, execution, PR and Dashboards were compared for fit at
  390 and desktop in both modes. Remaining differences for the maintainer:
  1. Overview Service rows show no Card description line, no Error logs or
     Last signal column and no Metrics link (mock has them). Ruling B: keep
     as built.
  2. Overview has no Signal coverage panel and no coverage prose (removed
     by the approved amendment; recorded, not restored). Ruling B: keep as
     built.
  3. Overview fifth tile reads "Traced services" (approved full
     distinct-Service count) where the mock reads "Services reporting any
     signal"; Services subtitle "This range, highest error rate first"
     vs "24 hours, most error spans first". Ruling B: keep the tile label
     and subtitle as built.
  4. Overview range line is absolute (`2026-10-20 00:00 to … UTC`) vs the
     mock's "Last 24 hours to 14:30 UTC"; Environment and Service selectors
     sit apart at desktop and stack full-width at 390 (mock keeps
     Environment beside the presets); production adds Save as dashboard and
     per-chart Open in Query (approved). Ruling B: keep the range line,
     selector placement and both actions as built.
  5. At 390 long Service names wrapped to three lines. Ruling B: fixed. The
     link is one line with an ellipsis (`max-width: min(32ch, 40vw)`) and
     its `title` holds the full name (`:1082`–`:1085`, 320–1440, both modes).
  6. Verify at 390 crushed its columns to two-letter headers. Ruling C:
     fixed. The executions table keeps `table-layout: fixed` with
     `min-width: 720px`, so it still fits its region at 1280 (existing
     assertion) and at 390 scrolls inside the labeled `executions rows`
     region, now keyboard-focusable with a visible focus ring
     (`RecordTable.svelte`). `:2580`–`:2588`: the region scrolls, the page
     does not, every header is at least 64 px wide, Tab reaches the region
     and End/ArrowRight scroll it. This replaces the earlier assertion that
     the table fits at 390.
  7. PR page at 390: the members table looked clipped. Ruling C: the
     `.outs-wrap` region already scrolled locally; it is now
     keyboard-focusable with a focus ring (`ReviewSets.svelte`,
     `RepositorySheet.svelte`). `:4156`–`:4167` (390 px touch): no page
     sideways scroll, the region ends inside the screen and scrolls
     locally, Tab reaches it, ArrowRight scrolls it, and the Verdict header
     scrolls into view inside it.
  - Keyboard reach (decision D; `tabsTo` at `:153` presses Tab from the page
    start until the control has focus): Overview `:1095`–`:1105`
    Environment selector (ArrowDown changes the selection), a Service row's
    Traces link and the 7d range preset (Enter); Traces `:1553`–`:1564`
    Older paging, the `+ Service` facet toggle, a facet value and the first
    row (Enter opens the trace); Verify `:2518`–`:2523` Older/Newer paging,
    plus the members region above; PR `:4140` the member link (Enter), plus
    `:4161` the members region.
- **Library hosts.** `mise run ui:check` (preamble imports
  `wyrd-ai-ui/loaders` and `wyrd-ai-ui/mcp`): exit 0, 197 passed, 0 errors.
  `pnpm --filter @wyrd/example-ui-app check`: 0 errors; `build`: done. Node
  and MCP hosts are exercised by the native tests of scenarios 1–9. No new
  shipped surface.
- **Removed `ExecutedQuery.range`.** No consumer reads it: repository-wide
  search (Rust SDK/server, Python SDK and tests, TS SDK, `wyrd-ui`, MCP, CLI,
  docs, examples) finds only `executed.sql`/`params`/`population` reads
  (`dashboards-host.ts:54,72`, `service-charts.ts:153`,
  `query/+page.server.ts:79`, `pg_analytics.rs:824,863`,
  `test_saved_analytics.py:109`); the remaining `range` fields are the
  separate `ChartExecution`/`DashboardExecution.range`.
- **Commands** (`mise exec -- scripts/postgres/with-test-postgres.sh -- env
  WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test
  src/lib/ui-pages.integration.test.ts -t '<name>'`):
  - `^Observe Overview investigates one population and opens each signal with its context$`: 1 passed.
  - `^(the Verify dashboard filters, groups, brushes, pages, opens an execution and returns to the same list|a person follows a pull request into its code review report, …)$`: 2 passed.
  - With `WYRD_UI_CAPTURE_DIR`, Overview, canvas, Verify, exact execution,
    dashboard and pinned-review tests: 5 passed; the canvas test failed, then passed (1 passed) after
    the fix below.
  - Diagnosis, `observe boards match approved canvas` (`:1204`).
    **Symptom:** Metrics legend rows `expected +0 to be 2`. **Evidence:**
    `observe-host.ts::selectedMetric` returns `undefined` unless `where`
    holds `=` clauses on `metric_name`, `metric_type` and `unit` (scenario 4,
    commit `896d4862f`); the canvas URL (`:1202`) sent only `metric_name`, so
    `listInputs` read no series. **Cause:** stale test URL missed by
    `896d4862f` (the Metrics journey's `selecting(...)` was updated). **Fix
    site:** the canvas URL only, adding `metric_type=gauge`, `unit=1` (the
    seeded meaning); no other caller selects by name alone (read-only
    diagnostician confirmed).
  - `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server --run-ignored=all -E 'test(=query::an_http_read_runs_the_same_postgres_statements_at_one_and_fifty_rows)'"`: 1 passed.
  - `mise run fmt`, `mise run lints`, `mise run ui:check`: exit 0.
    `codegen:check` not applicable (no schema change).
  - After decisions A–D (same prefix): `^Observe Overview investigates one population and opens each signal with its context$`,
    `^Observe reads support once per population, stops it when superseded or left, and Live waits for it$`,
    `^the Verify dashboard filters, groups, brushes, pages, opens an execution and returns to the same list$`
    and the pinned review-set PR journey: each 1 passed. The scenario 8
    nextest command: 1 passed. `mise run ui:check`: exit 0, 197 passed,
    svelte-check 0 errors. `mise run fmt`, `mise run lints`: exit 0.
    `codegen:check` not applicable (no schema, catalog or error change).

Reconciliation (2026-12-01, after re-reading scenarios 1–10; updated after
maintainer decisions A–D):

| Scenario | Verdict | Open item |
|---|---|---|
| 1 Overview | PASS | Cancellation closed by decision A |
| 2 Traces/Spans | PASS | — |
| 3 Logs | PASS | — |
| 4 Metrics | PASS | — |
| 5 Histograms | PASS | — |
| 6 Overview copies / Dashboards | PASS | — |
| 7 Verify discovery | PASS | Facet abort closed under scenario 10 |
| 8 Exact execution | PASS | Endpoint SQL captured at 1 and 50 members (decision D) |
| 9 PR UI | PASS | Wire counts instead of a TS bridge (recorded deviation) |
| 10 Connected proof | PASS | Decisions A–D applied; mock differences 1–4 kept by ruling B |

## Focused verification and handoff

Use the existing UI test owners named above, `ui-fixtures.ts`,
`dashboards-host.test.ts` and approved Metrics comparison/native fixtures.
Existing real-server journeys use WyrdTestServer/repository Postgres and stock
SDK/HTTP/OTLP, with Chromium for production BFF interactions. Prepare their
existing runners with `mise run ts:build`, `mise run ts:build:testing` and
`mise run build:server`; the browser fixture builds the production BFF itself.

These exact existing selections are starting proof to retain/adapt, not claims
that the current tests cover the new scenarios. The implementer records focused
commands for added/renamed tests in the relevant scenario, including new PR
budget scenarios supplied by the predecessor fixture/bridge:

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 \
  pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts \
  -t '^(authenticated traces and spans|authenticated logs investigation|authenticated metrics investigation|Observe Overview investigates one population and opens each signal with its context|Observe reads support once per population, stops it when superseded or left, and Live waits for it|an exact execution page keeps its selection through refresh, downloads a retained file and cancels once|a dashboard reads every panel in one execution per range, edits as a draft, merges a stale save and duplicates)$'
mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 \
  pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts \
  -t '^(Overview counts each observed root once and each Service its own entry spans|an unfinished execution shows recorded progress and retained outputs through every authorized host, and cancels once|a reader of the subject but not the Verifier previews and downloads a recorded step output)$'
```

Complete `mise run ui:check` and applicable `mise run codegen:check`. Changes to
Rust/SQL owners additionally run their exact focused owner tests and applicable
format/lint/authority-doc checks through mise; select actual tests from source,
not invented future nextest names. No benchmark or broad `gate` is required here.
Full cross-task/shipped-surface aggregate verification remains CLOSE-003/change
review. Do not rerun unrelated suites to manufacture additional evidence.

Return retained/adapted/removed behavior, actual integrated input/candidate,
scenario assertions and commands/results, read/plan evidence and any material
limitations to the caller. The maintainer initiates task review. This packet
does not implement, commit, merge, launch reviews or claim predecessor PASS.
