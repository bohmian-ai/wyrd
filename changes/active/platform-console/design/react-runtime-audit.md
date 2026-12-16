# React migration runtime audit

15 December 2026 · [TASK-001](../tasks/TASK-001-route-regressions.md) · before repairs

**Fix workspace isolation first.** The React Metrics explorer can display metric names from a previous workspace. Home can tell an operator that no verifications failed when the reads failed. Ordinary execution opens also pay for seven extra Bifrost reads. These reproduce on React before the console spike. Keep the spike and repair the route behavior before styling.

## Reproduction and priority

### 1. Metrics retains the previous workspace

Use the board journey's real server, PostgreSQL and two authenticated workspaces in one Chromium context. Ingest distinct OTLP metric names `alpha.audit` and `beta.audit` through each workspace's `/v1/metrics` at the same timestamp. Open A's `/observe?signal=metrics` with absolute bounds from one hour before to one minute after that timestamp. Use the board journey's same-document history transition (pushState and popstate) to change only the tenant to B.

| Step | Names request | Visible names |
|---|---|---|
| Open A | A | alpha.audit |
| Switch to B | None | alpha.audit |
| Reload B | B | beta.audit |
| Fresh A, hold its request, switch to B | A held, none for B | Neither |
| Release A while on B | None for B | alpha.audit |

Both sessions were authorized. This establishes stale client display. It does not establish unauthorized access at the server or exposure of series values. The same-document transition matters. A full reload masks the defect. In `app/components/observe/MetricsExplorer.tsx:114–134,165–176,195–213` request identity omits tenant, and `app/routes/tenant-observe.tsx:598` reuses the component. Scope its lifetime to the tenant, invalidate outstanding work and test both cases above plus selected series, refinements and Back.

### 2. Failed reads look like empty results

Return a controlled 403 for query and Card inventory requests on Home. The host mapped the synthetic failure to an upstream error. Svelte displayed section errors. React displayed “No failed verifications in the last 6h”, zero services and zero Cards. The smaller React request count also reflects missing Home selection, dashboard execution and trend workflows. Restore section states and saved Home behavior together.

With Logs facets closed and query requests refused, React showed an upstream error alongside “No log records in this range.” Svelte exposed the list failure. Separately, refusing one facet on Logs or Verify lost its individual error. Preserve successful sibling panels and show the affected read's error. Both hosts rejected malformed Verify dates before any analytical read.

### 3. Execution opening cost

On the same completed direct execution, document time to first byte was **333, 342, 319 ms** in Svelte and **607, 680, 642 ms** in React. The median difference was **309 ms**. One Verify row click to a visible Refresh control took **343 vs 728 ms**, including locator and browser work. These are separate measurements.

| Click path | Svelte duration | React duration | React Bifrost reads |
|---|---:|---:|---:|
| Session | 9 ms | 12 ms | 0 |
| Status | 220 ms | 234 ms | 3 |
| Exact Verifier | 23 ms | 27 ms | 1 |
| Details | — | 226 ms | 3 |
| Publications | — | 128 ms, 404 | 2 |
| Invocations | — | 131 ms, 404 | 2 |

React started status at +95 ms, then definition, details and publications together at +331–332 ms. Invocations ran from +559 to +690 ms. The middle wave waits for the longest call. Summing every duration would double-count work. The two 404s still cost four reads. Svelte stopped after definition. Both used the same Rust server.

The React route forces outputs, eager details and a subsequent invocation lookup. Restore the shared loader's selection-driven behavior. The comparison establishes what changed, with no evidence that the additional calls were necessary for ordinary opens. Svelte explicitly read details for `?node=report`. Its PR flow linked to that page. React added an inline preview that relies on eager details from the bare URL. Keep the preview and request report data explicitly. React preview including feedback took 2 browser requests, 9 upstream calls and 11 Bifrost reads. Closing it took none.

### 4. Other interaction changes

- **Streaming.** Delay Card inventory by 1,500 ms. Home first byte moved to 42 ms in Svelte and 1,563 ms in React. Delay each Gateway Overview query by 1,500 ms with a fixed `at`. First byte was 99 vs 3,213 ms across two query waves. Delaying the admin overview response instead blocked both hosts (1,557 vs 1,554 ms). Both also redirect the bare URL to freeze the window. Restore independent analytics rendering. The redirect predates the migration.
- **Boards.** Verify and Traces issue the same number of analytical reads, but React starts support after hydration. Logs adds Level and Service by default. Closing facets reduced React Logs to 2 browser requests, 5 upstream calls and 2 Bifrost reads. Log selection and switching each read list and detail. Trace selection reads four times versus two. Closing either still reads the list. From a span, the visible Logs filter included only span ID. Preserve trace identity too.
- **Verify.** The populated Verifier facet lacked its exact link. With a row hovered, changing the next Live response's order in the probe replaced the first row without Resume. This controlled refresh tests row stability. Natural arrivals still need coverage. Restore the SQL bar and support editable predicates as required by TASK-001.
- **PR history.** Pinning the latest review made three analytical reads. Returning to latest on the unchanged first page made four, including history. Reuse history while its identity and cursor stay fixed.
- **Account and settings.** Account adds access counts. Expiration Set, Clear and Gateway More each made 2 browser requests and 5 upstream calls including an unrelated counts refresh. These three probes simulated successful operations or pagination without changing stored policy. Preserve intentional identity refresh. A platform replica change repeated session and status in the unconfigured state.
- **Cards.** Hovering the same support-prompt link shifted four upstream calls earlier in Svelte. Click to URL change measured 32 vs 127 ms once. Total reads through click were identical. Keep React demand loading to avoid paying for abandoned hovers.
- **Working paths.** Recorded points Next changed the 50-row page and Previous restored it. Keep the dedicated pager. Query rejected a tableless selection and returned a row for `SELECT service_name FROM bifrost.traces.spans LIMIT 1` with a single analytical read. Platform entry counts matched throughout the sampled routes.

## Paired request counts

Each cell shows **Svelte → React** for one settled navigation or interaction. Entries include redirects and hydration. Actions exclude the preceding page load. Review includes React's feedback request. The trace actions refer to the pre-spike dialog.

| Journey | Browser | Upstream | Bifrost | PostgreSQL events |
|---|---:|---:|---:|---:|
| Home | 1 → 1 | 10 → 6 | 5 → 2 | 77 → 47 |
| Verify | 1 → 2 | 9 → 9 | 5 → 5 | 65 → 65 |
| Verify invalid dates | 1 → 1 | 3 → 2 | 0 → 0 | 27 → 18 |
| Direct execution, document | 1 → 1 | 5 → 7 | 4 → 11 | 51 → 77 |
| Direct execution, row click | 1 → 1 | 3 → 6 | 4 → 11 | 33 → 68 |
| Queued execution | 1 → 1 | 5 → 7 | 3 → 7 | 50 → 73 |
| Explicit report | 1 → 2 | 7 → 10 | 7 → 11 | 68 → 103 |
| Logs, defaults | 1 → 4 | 5 → 9 | 2 → 4 | 39 → 69 |
| Open log | 1 → 1 | 2 → 3 | 1 → 2 | 15 → 21 |
| Close log | 1 → 1 | 1 → 2 | 0 → 1 | 9 → 15 |
| Traces | 1 → 2 | 10 → 10 | 7 → 7 | 69 → 69 |
| Open trace | 1 → 1 | 3 → 5 | 2 → 4 | 21 → 33 |
| Close trace | 1 → 1 | 1 → 3 | 0 → 2 | 9 → 21 |
| Metrics, Recorded points | 1 → 2 | 5 → 5 | 2 → 2 | 39 → 39 |
| Observe Overview | 11 → 11 | 23 → 22 | 10 → 10 | 177 → 168 |
| Dashboard list | 1 → 1 | 4 → 3 | 0 → 0 | 35 → 26 |
| Browser | 2 → 2 | 7 → 5 | 0 → 0 | 62 → 44 |
| Query | 1 → 1 | 5 → 4 | 0 → 0 | 45 → 36 |
| Cards | 1 → 1 | 4 → 3 | 0 → 0 | 36 → 27 |
| Card hover | 1 → 0 | 4 → 0 | 1 → 0 | 38 → 0 |
| Card click after hover | 0 → 1 | 0 → 4 | 0 → 1 | 0 → 38 |
| Repositories | 1 → 1 | 5 → 4 | 0 → 0 | 44 → 35 |
| Repository selection | 1 → 1 | 4 → 4 | 2 → 2 | 36 → 36 |
| Pull request | 2 → 2 | 12 → 10 | 5 → 5 | 100 → 82 |
| Account | 1 → 1 | 5 → 6 | 0 → 0 | 45 → 54 |
| People | 1 → 1 | 6 → 5 | 0 → 0 | 56 → 47 |
| Roles | 1 → 1 | 5 → 4 | 0 → 0 | 45 → 36 |
| Service accounts | 1 → 1 | 5 → 4 | 0 → 0 | 45 → 36 |
| Sign-in settings | 1 → 1 | 7 → 6 | 0 → 0 | 62 → 53 |
| Secrets | 1 → 1 | 8 → 7 | 0 → 0 | 68 → 59 |
| Integrations | 1 → 1 | 5 → 4 | 0 → 0 | 44 → 35 |
| GitHub | 1 → 1 | 6 → 5 | 0 → 0 | 53 → 44 |
| Usage | 1 → 1 | 5 → 4 | 2 → 2 | 48 → 39 |
| Expiration | 1 → 1 | 5 → 4 | 0 → 0 | 43 → 34 |
| Gateway Overview, bare | 2 → 2 | 16 → 14 | 7 → 7 | 122 → 104 |
| Gateway Overview, fixed window | 1 → 1 | 12 → 11 | 7 → 7 | 86 → 77 |
| Gateway Controls | 2 → 2 | 9 → 8 | 1 → 1 | 78 → 69 |
| Gateway Deployments | 1 → 1 | 5 → 4 | 0 → 0 | 45 → 36 |
| Gateway Pricing | 1 → 1 | 5 → 4 | 0 → 0 | 46 → 37 |
| Platform overview | 1 → 1 | 2 → 2 | 0 → 0 | 12 → 12 |
| Platform workspaces | 1 → 1 | 2 → 2 | 0 → 0 | 6 → 6 |
| Platform admins | 1 → 1 | 2 → 2 | 0 → 0 | 6 → 6 |
| Platform providers | 1 → 1 | 2 → 2 | 0 → 0 | 6 → 6 |
| Platform mail | 1 → 1 | 2 → 2 | 0 → 0 | 6 → 6 |
| Platform secrets | 1 → 1 | 1 → 1 | 0 → 0 | 2 → 2 |
| Platform Performance | 1 → 1 | 2 → 2 | 0 → 0 | 4 → 4 |

## Method and limits

Compared production UI builds from Svelte `8f9c1e979` and pre-spike React `d7d81b501` with the same current SDK, local Rust server, authenticated records and Chromium viewport (1440 × 900). The server came from `mise run dev:full` in `spike/platform-console` at `2e3712c5b`. This isolates host behavior against today's API. It does not reconstruct the historical server. Used fixed board bounds for selection checks. Compared the same execution identifiers and waited for requests to settle between actions.

Browser counts cover documents, fetch and XHR excluding route manifests and assets. A recording proxy counted host-to-server requests including session, profile and failed lookups. Matched server request starts by path and time against each action. Bifrost counts use Oracle sealed-cut events, including internal reads behind domain endpoints. PostgreSQL counts are request-scoped SQLx debug events including authorization and transaction management. Background work is excluded. These diagnostic counts can vary and cannot replace StatementCapture or query-plan tests. Times are local observations with debug logging enabled.

- `mise run test:identity:ui` passed all three selected journeys. `mise run test:board:ui` passed 13/13 browser checks on the full rerun. The first run timed out waiting for the saved dashboard canvas while another build overlapped. The brush test passed alone and on rerun. Cause remains unproven.
- In the two-workspace fixture with 70 versus 3 records, React upstream calls and direct query requests stayed at 9/5 for Verify, 9/4 for Logs, 6/2 for Home and 6/0 for Account. This checks request growth only. The separate Metrics reproduction used a temporary extension of the real browser journey. Add permanent regression coverage in TASK-001.
- The local queued batch returned 415 and produced inconclusive results. The queued row measures opening that record only. Successful queued settlement, configured platform telemetry, real key and deployment cursors, policy writes, natural Live arrivals and the full set of failure and permission combinations remain unverified. Route entry counts do not establish full workflow parity. The audit covers migration behavior before implementation. TASK-001 and TASK-002 jointly verify the combined result.
