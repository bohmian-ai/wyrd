# CLOSE-002 r1 Specialist Review — UI/Host State, Cancellation Lifecycle, Paging & Read Budgets (`invariant-rev`)

- **Subject:** `40fbc7387d50c9bb1c5e9a9369b3079623f65acc...5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`
- **Spec / Task:** `SPEC-wyrd-ui-refresh` rev 7 (`REQ-001`, `REQ-005`, `REQ-011`, `REQ-032`–`REQ-034`), `CLOSE-002-observe-verify-reconciliation.md`
- **Result:** 2 proposed blocking findings (`INV-1`, `INV-2`).

---

## Boundary Coverage Summary

### 1. Cancellation, supersession, and section isolation
- **Inspected:**
  - `src/lib/server/support.ts`, `src/lib/streamed.svelte.ts`
  - `src/routes/t/[tenantKey]/ui/load/+server.ts`
  - `src/routes/t/[tenantKey]/observe/overview/{+page.server.ts,+page@[tenantKey].svelte,support/+server.ts}`
  - `src/routes/t/[tenantKey]/observe/{+layout.server.ts,+layout.svelte,+page.server.ts,support/+server.ts,metrics/+server.ts}`
  - `src/routes/t/[tenantKey]/verify/{+page.server.ts,+page.svelte,support/+server.ts}`
- **Verified sound:**
  - `untilDeparted` (`src/lib/server/support.ts:107-117`) attaches a one-shot socket `close` listener, composes `AbortSignal.any([event.request.signal, departed.signal])`, and removes the listener in `finally` (no listener leak on keep-alive sockets).
  - `Streamed` (`src/lib/streamed.svelte.ts:24-124`) aborts superseded fetches via `#reading?.abort()`, ignores stale resolutions/rejections via monotonic `#latest`, avoids unhandled rejections on `read()`, and clears pending state cleanly.
  - Overview (`observe/overview/+page.server.ts`, `support/+server.ts`, `+page@[tenantKey].svelte`): `+page.server.ts` resolves range once and reads no telemetry; client fires 10 independent `Streamed` reads to `observe/overview/support/+server.ts` (wrapped in `untilDeparted`); `onDestroy` stops all 10; `settled()` returns `undefined` while `read.pending` so stale values never display for a new selection.
  - `ui/load/+server.ts`, `observe/support/+server.ts`, and `verify/support/+server.ts` all wrap upstream reads in `untilDeparted`.
  - `observe/+layout.svelte:116` guards facet completion with `if (reading.get(column) === controller)` and aborts all in-flight facet controllers on `onDestroy`.
- **Defects found:**
  - `INV-1`: `observe/metrics/+server.ts` passes `request.signal` directly instead of wrapping in `untilDeparted`, and `offerKeys` in `observe/+layout.svelte:383` passes no `AbortSignal`.
  - `INV-2`: `verify/+page.svelte:100` writes `extra` without checking `reading.get(column) === controller`, allowing a late-resolving facet response after population change or facet close to permanently shadow newer `support` counts.

### 2. Cursor paging, `wyrd_row_id` tie-breaking, and URL state
- **Inspected:** `packages/ui/src/lib/{observe.ts,execution.ts,schemas.ts,repositories.ts}`, `src/lib/{observe-host.ts,verify-host.ts,repositories-host.ts}`, `src/routes/t/[tenantKey]/repositories/[name]/pulls/[number]/{+layout.server.ts,+page.server.ts,+page.svelte}`, `changes/active/wyrd-ui-refresh/review/close-002-row-identity/proposal.md`.
- **Verified sound:**
  - `TIES.logs = ['wyrd_row_id']`, `TIES.metrics = ['wyrd_row_id']` (`schemas.ts:405-406`), `HEX` includes `'wyrd_row_id'` (`observe.ts:397`), and `wyrd_row_id` is non-null by approved contract (`close-002-row-identity/proposal.md:1,49`).
  - `orderKeys`, `beyond`, `listQuery`, and `loadRecordTable` (`observe.ts:406-463,2065-2074`): strict `<`/`>` tie-breaking in `(sort, time DESC, tie ASC)` forward and reversed `(sort, time ASC, tie DESC)` backward with `.reverse()` restoration and reload-to-page-1 when `!more` on backward navigation.
  - Cursor reset on filter/range/sort/signal/WHERE change is enforced centrally via `moved()` (`observe-host.ts:259-262`), used by `observe/+layout.svelte`, `observe/+page.server.ts` (`?/where`), and `verify/+page.svelte`.
  - Execution session members URL state (`verify-host.ts:86,106`, `schemas.ts:218`, `execution.ts:291-302`): `members` offset validated as non-negative multiple of 50, omitted at 0, hydrated with one `executionsById` query.
  - PR history/members cursor paging and exact pin (`observe.ts:1866-2018`, `pulls/[number]/{+layout.server.ts,+page.server.ts}`): P1 (`HISTORY_KEYS = [observed_at DESC, generation DESC]`) and P2 (`MEMBER_KEYS = [verifier_ref['name'], verifier_ref['version'], verifier_card_uid, execution_id]`) use `beyond(..., false)`; a missing pin returns `empty` and never substitutes latest; history and member cursors preserve each other.

### 3. SQL-owned calculations & `plot.ts` invariant
- **Inspected:** `packages/ui/src/lib/plot.ts`, `packages/ui/src/lib/observe.ts`, `packages/ui/src/lib/schemas.ts`, `packages/ui/src/lib/execution.ts`.
- **Verified sound:**
  - `plot.ts` strictly groups and formats SQL-produced points (`timeSeries`, `recordedSeries`, `barRows`) with no client-side summing, ranking, "other" tail folding, or histogram statistics.
  - All user inputs (filters, range bounds, bucket intervals, group keys, cursors, IDs, PR identity/pins) are either allowlist-validated against `SIGNALS` / `METRIC_GROUP_KEYS` or bound via `$n` parameters (`Binds.bind`), with `where_sql` server-validated via `bifrost.validate_predicate`.
  - Metrics numeric/histogram SQL, cadence probing (`CADENCE_PROBES = [600, 3600]`, `metricResolution`, `snapCadence`), Overview 10 plain reads, Verify shared `executionSource` (`EXECUTIONS`, `executionsById`, `executionsOfBinding`, conditional `withReviews`), and PR P1–P4 reads all match their page contracts.

### 4. Read budgets, hover preload, responsive/keyboard invariants & removed-field reconciliation
- **Inspected:** `packages/ui/src/lib/components/{RecordTable.svelte,ReviewSets.svelte,RepositorySheet.svelte,VerificationExecution.svelte}`, `brand/components.json`, `packages/ui/src/lib/catalog.json`, `src/routes/_gallery/+page.svelte`, `src/routes/t/[tenantKey]/repositories/[name]/+page.svelte`, `src/routes/t/[tenantKey]/verify/executions/[executionId]/+page.svelte`.
- **Verified sound:**
  - Statement/wave/HTTP budgets match page contracts across Overview (10 reads, 1 wave), Traces/Spans (7/6 base + 1 per opened facet), Logs (2 base + 1 per opened facet), Metrics (P+1 initial, 2P+3 cumulative worst case), Verify (5 default / 12 all-9-open + 1 `cards.lookup`), Execution (1 member summary query per 50 IDs, 2 drift queries), and PR (4 statements / 4 waves latest, P1-only history continuation, P2–P4 member continuation).
  - Real `<a href>` links in `ReviewSets.svelte` (via `link` prop from `pulls/[number]/+page.svelte`), Overview, and Observe enable SvelteKit hover preloading with zero per-row detail fetches on list render.
  - 390 px horizontal scroll & keyboard-focusable regions with `--declare` focus rings are implemented in `RecordTable.svelte:315-320,708-710,829`, `ReviewSets.svelte:129`, `RepositorySheet.svelte:166`, and `observe/overview/+page@[tenantKey].svelte:255,338`. All modified components use brand CSS tokens without hardcoded hex values.
  - Repository-wide grep confirms all removed `pull_request.generation`, `pull_request.members`, and `.sets` consumers were reconciled across schemas, `catalog.json`, `brand/components.json`, `_gallery/+page.svelte`, `ui-fixtures.ts`, routes, and components.

---

## Proposed Blocking Findings

### INV-1 — `observe/metrics/+server.ts` does not cancel upstream Bifrost queries on client abort/departure

- **Classification:** `INCORRECT` / `EVIDENCE_GAP`
- **Requirement / Authority:**
  - `spec.md` REQ-032 & Acceptance observations (L711): *"Hold/refuse sections to prove local rendering and cancel obsolete loads."*
  - `design/closeout-001-sql/observe/metrics.md` (L165–166: *"keep current chart displayed and cancel stale work"*; L241–245: *"Search retains the existing 200ms debounce/cancellation... Range/WHERE/facet changes invalidate affected data; cancel stale loads"*).
  - `CLOSE-002` S4 (L454–455) and S10 (L1091–1093).
  - Shared cancellation owner: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/server/support.ts:100-117` (`untilDeparted`).
- **Location:**
  - `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/metrics/+server.ts:21,33`
  - `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/+layout.svelte:375-386`
- **Starting conditions and trigger:**
  1. An authenticated user opens Observe → Metrics on a cumulative counter or histogram (which triggers background `GET /observe/metrics?cadence` followed by `GET /observe/metrics?chart=<seconds>`), or types in the metric rail search (`GET /observe/metrics?q=...`), or focuses the Group-by picker (`GET /observe/metrics?keys=`).
  2. While the upstream Bifrost query is still running, the user selects another metric, changes filters/range, or navigates away from Observe.
- **Expected behavior:**
  - The browser aborts the superseded/departed `fetch`, closing the HTTP connection; the server handler detects connection departure via `untilDeparted` and aborts the `AbortSignal` passed to `loadMetricCadence` / `loadMetric` / `loadMetricNames` / `loadMetricKeys`, cancelling the upstream Bifrost/Oracle query (matching `observe/support/+server.ts:24`, `observe/overview/support/+server.ts:26`, `verify/support/+server.ts:34-35`, and `ui/load/+server.ts:28`).
- **Actual behavior / missing proof:**
  - `observe/metrics/+server.ts:33` constructs `context` with `signal: request.signal` directly without `untilDeparted`. As `src/lib/server/support.ts:102-104` explicitly documents (and as the task's own S2 diagnosis proved for `ui/load/+server.ts`), the SvelteKit Node adapter only aborts `request.signal` while a request body is arriving; for a `GET` request, abandoning the connection never aborts `request.signal`, so upstream Bifrost queries run to completion.
  - In addition, `offerKeys` (`observe/+layout.svelte:383`) calls `fetch(`${base}/observe/metrics?${params}`)` with no `AbortController`/`signal`, so switching metrics or leaving the page never even closes the `keys` request.
  - The Metrics browser test (`src/lib/ui-pages.integration.test.ts:753-765`) only delays response delivery client-side via `page.route` and never verifies upstream query cancellation (`abandoned`) on the server.
- **Concrete evidence:**
  - `observe/metrics/+server.ts:21,33`: `export const GET: RequestHandler = async ({ locals, url, request }) => { ... const context = { executor: nodeExecutor(session.client()), range: range.data, signal: request.signal };` (no import or call to `untilDeparted`).
  - `observe/+layout.svelte:383`: `const response = await fetch(`${base}/observe/metrics?${params}`).catch(() => undefined);` (no `signal`).
  - `src/lib/server/support.ts:102-104`: *"The Node adapter aborts `request.signal` only while the request body is still arriving, so a GET the browser abandons would otherwise read to the end."*
- **Consequence:**
  - Superseded or abandoned cadence probes, cumulative chart refinement reads (up to 3 statements per refresh), debounced rail searches, and key-suggestion scans continue running on Bifrost/Oracle after the user has moved on or left the page.
- **Smallest testable correction:**
  1. In `observe/metrics/+server.ts`, wrap the upstream loader calls (`loadMetricKeys`, `loadMetricCadence`, `loadMetric`, `loadMetricNames`) in `untilDeparted(event, (signal) => ...)`.
  2. In `observe/+layout.svelte`, track an `AbortController` for `offerKeys` and abort it when superseded or on `onDestroy`.
  3. Add a browser integration assertion (using the existing `supportGate` hook in `ui-pages.integration.test.ts`) proving that superseding or departing during a held `/observe/metrics?chart=` or `?cadence` read closes the upstream query (`abandoned`).

---

### INV-2 — Unchecked late facet response in Verify can overwrite and permanently shadow a newer population's facet counts

- **Classification:** `INCORRECT`
- **Requirement / Authority:**
  - `spec.md` REQ-033 (L660): *"Sections render independently and stale loads cannot replace a newer selection."*
  - `CLOSE-002` S7 (L708: *"stale-response cancellation"*) and S10 (L1093: *"stale values never replace a newer selection"*).
- **Location:**
  - `crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/verify/+page.svelte:96-101,112`
- **Starting conditions and trigger:**
  1. On Verify, the user opens a lazy facet (e.g., `verifier_card_uid`) under population A; `toggleFacet` stores `controller` in `reading.set(column, controller)` and starts `fetch('/verify/support?facets=verifier_card_uid&charts=0', { signal: controller.signal })`.
  2. The HTTP 200 response arrives and `await response.json()` resolves on the already-buffered body while the user changes a filter/range to population B (running `forget()` in `$effect.pre` and starting `readSupport()` for population B) or closes the facet.
- **Expected behavior:**
  - Because `controller` was superseded/removed by `forget()` or `toggleFacet`, its late `.then` callback must be ignored and must not write to `extra` (matching `observe/+layout.svelte:116`: `if (reading.get(column) === controller)`).
- **Actual behavior:**
  - `verify/+page.svelte:100` writes `extra = { ...extra, [column]: { facet: body.facets[column], labels: body.labels } };` unconditionally, without checking `reading.get(column) === controller` (even though `.finally` on line 107 already checks `reading.get(column) === controller`).
  - Because `facetOf(column)` on line 112 resolves `extra[column]?.facet ?? (countedFacets.includes(column) ? support?.facets[column] : undefined)`, the stale population A facet written into `extra` takes precedence over and permanently shadows population B's `support?.facets[column]` (and merges stale labels into `labels` on line 110) until the next population change or manual facet toggle.
- **Concrete evidence:**
  - `verify/+page.svelte:96-107`:
    ```ts
    fetch(`${base}/verify/support?${search}`, { signal: controller.signal })
      .then(async (response) => {
        const body = await response.json();
        if (!response.ok) throw body;
        extra = { ...extra, [column]: { facet: body.facets[column], labels: body.labels } };
      })
      .catch((error: unknown) => {
        if (controller.signal.aborted) return;
        ...
      })
      .finally(() => reading.get(column) === controller && reading.delete(column));
    ```
  - Compare sibling owner `observe/+layout.svelte:116`:
    `if (reading.get(column) === controller) facetReads = { ...facetReads, [column]: { facet: body as FacetRailProps } };`
- **Consequence:**
  - A stale facet response from a superseded population can overwrite `extra` and permanently shadow the newer population's facet counts and Verifier labels.
- **Smallest testable correction:**
  - Guard `verify/+page.svelte:100` with `if (reading.get(column) === controller)` (and similarly guard the `.catch` write on line 105 with `reading.get(column) === controller`), and add a focused unit/component test verifying that a facet response resolving after population change or facet close does not populate `extra`.
