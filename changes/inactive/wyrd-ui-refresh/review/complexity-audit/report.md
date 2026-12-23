The concern is justified. The refresh repeatedly optimizes for **one statement or one scan**, then adds SQL flags, result decoders, browser aggregation, and tests to preserve that optimization. Several implementations also lose information or change the mock’s meaning.

Recommend replacing the packed reads panel by panel. Keep bounded pagination, parameter binding, tenant authority, and necessary domain semantics. Delete the machinery that exists only to minimize statement counts.

This is a static source audit. I did not edit files or run tests. Mock comparisons below concern visible content and behavior; they are not a browser layout sign-off.

**Locations and branch identities**

Paths below use these prefixes:

| Prefix | Repository-relative path |
|---|---|
| `L/` | `crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/` |
| `H/` | `crates/wyrd/wyrd-server/wyrd-ui/src/lib/` |
| `R/` | `crates/wyrd/wyrd-server/wyrd-ui/src/routes/` |
| `S/` | `crates/wyrd/wyrd-server/src/` |
| `Q/` | `crates/wyrd/wyrd-sql/src/queries/` |

| Branch label | Audited branch tip |
|---|---|
| Integrated | `change/wyrd-ui-refresh`, `bce7e1c5a` |
| TASK-001 | `task/wyrd-ui-refresh/TASK-001`, `5993baab6` |
| TASK-002 | `task/wyrd-ui-refresh/TASK-002`, `9aec7b437` |
| PR-REVIEWS | `task/wyrd-ui-refresh/UIPERF-PR-REVIEWS`, `b73be90b1` |
| VERIFY | `task/wyrd-ui-refresh/UIPERF-VERIFY`, `05c931ca3` |
| PRINCIPALS | `task/wyrd-ui-refresh/UIPERF-PRINCIPALS`, `f66167adf` |

The branches contain older integrated files as well as their own changes. A whole-file transplant would restore superseded behavior in several places.

Bifrost tenant isolation is supplied by the authenticated physical-table binding. **Do not add a fictional `tenant_id` predicate to Bifrost SQL.** PostgreSQL queries retain `TenantConn`/RLS and applicable tenant predicates. See `architecture/bifrost-design.md:210`.

**High severity: incorrect populations, incomplete results, and growing reads**

1. **Observe requests follow trace membership instead of stamped Service identity.**

   **Locations:** Integrated `L/observe.ts:145`, `:1247`, `:1319`; TASK-002 `L/observe.ts:1309`.

   Integrated Overview finds matching traces, deduplicates their roots, groups trace/Service membership, then joins roots back by `trace_id`. A request can consequently count against Services that did not own its root. Selecting a Service also leaves unrelated trace membership work in the query.

   TASK-002 removes that Service/root join but substitutes roots plus SERVER/CONSUMER spans and retains span-identity deduplication. Its Service rows therefore describe a different population from the mock’s root-span totals.

   **Replacement:** use the root span’s stamped columns directly:

   ```sql
   SELECT service_name, service_version, deployment_environment,
          count(*) AS requests,
          count(*) FILTER (WHERE status_code = 2) AS errors,
          percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms,
          max(start_time_unix_nano) AS latest
   FROM bifrost.traces.spans
   WHERE start_time_unix_nano >= $1::timestamptz
     AND start_time_unix_nano < $2::timestamptz
     AND parent_span_id IS NULL
     AND ($3::text IS NULL OR service_name = $3)
     AND ($4::text IS NULL OR deployment_environment = $4)
   GROUP BY service_name, service_version, deployment_environment
   ORDER BY errors DESC, service_name, service_version,
            deployment_environment
   LIMIT 201
   ```

   **Delete:** `rootsOf`, Overview’s trace-membership join, Service-entry-span substitution, and span-identity dedup.

   The mock explicitly calls these requests root spans. Changing to per-Service entry spans requires changing that contract, not disguising the difference in implementation.

2. **Overview uses capped display rows as filter choices and complete population counts.**

   **Locations:** Integrated `L/observe.ts:1287`, `:1296`, `:1390`, `:1405`, `:1443`; `R/t/[tenantKey]/observe/overview/+page@[tenantKey].svelte:43`, `:66`, `:69`, `:83`.

   The SQL turns the selection into `selected` flags, keeps unselected groups for choices, orders selected groups first, then caps the result. TypeScript filters and merges these rows, derives the selectors, counts reporting Services, and computes coverage.

   A capped Services table cannot also be a complete selector or complete count. The three source lists can also produce more than 200 merged rows, and their concatenated order does not globally implement “most errors first.”

   **Replacement:** selection belongs in `WHERE`. Read selector values and scalar reporting counts separately. Read coverage separately. See the Overview target statements below.

   **Delete:** `keyed`, `perService`, selection flags, choice extraction from display rows, and complete-count claims derived from capped lists.

3. **Home selects the newest Service version from an arbitrary first 200 versions.**

   **Location:** Integrated `R/t/[tenantKey]/+page.server.ts:48–57`.

   It fetches 200 Card versions, rebuilds families in a `Map`, compares versions, sorts families, and takes 12. A family with many versions can crowd out another family; the actual highest version may also be outside the fetched page.

   TASK-001 correctly moves family selection to the server, but `Q/cards/list.rs:215–247` implements it using a recursive family walk, lateral probes, and a window count over all families before the page limit.

   **Replacement:** one server-owned latest-family listing and a separate count. Use the registry’s version columns and existing visibility policy:

   ```sql
   SELECT *
   FROM (
     SELECT DISTINCT ON (name)
            card_uid, kind, name, version, created_at, description
     FROM wyrd.cards
     WHERE data_tenant_id = wyrd.current_tenant()
       AND kind = 'Service'
       AND status NOT IN ('deleted', 'failed', 'expired')
       AND NOT version_is_prerelease
     ORDER BY name, version_major DESC, version_minor DESC,
              version_patch DESC, created_at DESC, card_uid DESC
   ) latest
   ORDER BY created_at DESC, card_uid DESC
   LIMIT 13
   ```

   Preserve the existing principal-visible restriction before selecting versions. Here `DISTINCT ON` expresses “one highest version per family”; it is not duplicate concealment.

   **Delete:** Home’s family reconstruction and the recursive loose-scan implementation unless measurements establish that this simpler bounded output is inadequate.

4. **Data drift exhausts every baseline-reader page before showing the page.**

   **Locations:** Integrated `H/subject-host.ts:37–49`, `:64–69`; `H/overview.ts:464–475`.

   `baselineReaders` follows cursors until exhaustion. `readDrift` then issues one query per 50 Verifiers, collects all answers, sorts them in JavaScript, and keeps 30 rows. Requests and retained data grow with the number of baseline readers.

   Worse, **the newest 30 results globally cannot establish the latest result of every Verifier**, which the Data mock requests. A busy Verifier can crowd another one out entirely.

   **Replacement:** make the baseline-reader collection an explicit bounded page. Read latest results for that bounded Verifier set with server-side latest-per-Verifier selection. Read history only for the selected check. Do not exhaust all registry pages.

   **Delete:** the unbounded cursor loop and global JavaScript top-30 merge.

   This needs a small contract correction: the page must state which baseline-reader page it shows. Silently omitting readers is not an acceptable substitute.

5. **Drift filtering relies on a JSON text search that does not mean “contains a drift requirement.”**

   **Locations:** Integrated `H/overview.ts:441–445`, `:478–500`; same retained approach in TASK-001.

   `to_json(o.output) LIKE '%"drift":%'` runs before `LIMIT 30`; JavaScript subsequently parses requirements and drops non-drift matches. Text elsewhere in an output can consume the row budget. The comment acknowledges this.

   **Replacement:** scope by the actual drift Verifier/binding supplied by the Card contract, read bounded result/output rows, and decode their typed requirement reports. If heterogeneous Verifier requirements need filtering, implement that once at the verification owner using the actual requirement structure.

   **Delete:** the JSON substring predicate and its defending “ponytail” comment.

   There is an authority discrepancy to resolve: the architecture and mock mention drift result features, but the checked-out built-in drift table module exposes observations, not a queryable `result_features` implementation. An executable replacement must not pretend that table exists.

6. **Integrated PR history limits member records before deduplicating generations.**

   **Locations:** Integrated `L/observe.ts:1725–1745`, `:1767`, `:1773–1776`.

   The page reads 201 `execution_inputs` rows, deduplicates generations in a JavaScript `Map`, and reports them as review sets. One large generation can occupy the history budget. Member retrieval then guesses an execution acceptance window from the set observation time, widened by only milliseconds.

   **Replacement:** use the approved `bifrost.github.pull_request_reviews` table from PR-REVIEWS. Query history and exact selection directly by provider identity and generation. See the PR target set below.

   **Delete:** `REVIEW_SETS_OF`, JSON predicates on `inputs`, `reviewSets`, and the guessed three-millisecond window.

7. **The PR-REVIEWS replacement packs three independent reads and unbounded membership into one result.**

   **Locations:** PR-REVIEWS `L/observe.ts:1764–1805`, `:1876–1889`; `L/execution.ts:114`.

   `reviewRead` builds current/history/chosen CTEs, explodes frozen members, reads inputs, statuses, checkpoints, results and outputs, assembles a nested member array, then unions tagged `current`, `page`, and `chosen` rows. JavaScript splits them again.

   `retainedHistory` supplies epoch-to-now bounds. Those are syntactic bounds over all retained history, not a selective investigation window. The outer row count also hides an arbitrarily large member array and full outputs.

   **Replacement:** separate history, optional exact pin, and a bounded member page. Preserve the approved generation table and Oracle fixes.

   **Delete:** `SET_OUT`, tag decoding, `assembled` member arrays, and current/history/chosen multiplexing. An exact pin outside the visible history page remains a legitimate additional read.

8. **Execution session members use N individual inspections and stop hydrating after 50.**

   **Location:** Integrated `L/execution.ts:234–237`.

   Selecting a session input issues up to 50 `verification.get_execution` calls. Remaining member IDs are returned without status. This is both N+1 and incomplete pagination.

   **Replacement:** retain VERIFY’s bounded member-page capability. Its server owner can authorize distinct parents and return one homogeneous page of member summaries.

   **Delete:** `MEMBER_READS` and the per-member `.run(...)` requests.

   VERIFY’s composed inspection is useful here: reusing one accepted revision and authorization context is real shared work. It does not require packing unrelated SQL panels.

9. **Verify lacks specific content in its mock.**

   **Locations:** Integrated `H/verify-host.ts:14`, `L/schemas.ts:332–337`; mock `verification-workflow-ui/design/mock/src/Verify.svelte:30`, `:182`.

   The mock includes a **Failed requirement** facet, a distinct **Repository** facet, and a **Failed** column. The production facet list omits the first two, and the default execution columns omit failed requirement IDs.

   **Replacement:** project failed requirement IDs and repository identity at the verification read owner, then expose them as ordinary fields. Filter before pagination. Do not fetch an output separately for every displayed execution.

   Keep status and verdict separate, as the current implementation already does.

10. **Card version paging still sorts incomplete populations in JavaScript.**

    **Locations:** Integrated `L/cards.ts:75–94`; TASK-001 `L/cards.ts:82–95`.

    Integrated code follows up to five 100-version pages and sorts the collected rows. TASK-001 improves the request count but sorts each registration-ordered page semantically. Neither gives globally semantic version order across pagination.

    TASK-001 `Q/cards/list.rs:263–330` adds a predecessor reader that fetches every prerelease on two version lines, then chooses in Rust. Its own comment acknowledges an unbounded prerelease population.

    **Replacement:** let the registry return semantic version order and its continuation. A semantic predecessor needs a canonical sortable precedence representation at the registry owner; until that exists, do not claim bounded predecessor lookup.

    **Delete:** the five-page preload and page-local semantic sorting.

11. **TASK-001 restores replaying all earlier inventory pages.**

    **Location:** TASK-001 `L/cards.ts:125–152`.

    `input.pages` causes a reload or Back navigation to read page one through page N again.

    **Replacement:** keep the integrated cursor-based implementation:

    ```ts
    const [answer] = await context.executor.run(
      [{ op: 'cards.list', limit: 50, cursor: input.cursor ?? null, ...filters }],
      context.signal
    );
    ```

    **Delete:** the `input.pages` loop. Do not merge this stale branch implementation over the integrated one.

**Medium severity: packing and unnecessary computation**

12. **Home and Service verification share a four-shape aggregate.**

    **Locations:** Integrated `H/overview.ts:125–189`.

    `readVerification` dynamically constructs grouping sets for attention, workloads, subjects and binding occurrences; generates `wanted` predicates over grouping flags; then rebuilds three maps.

    **Replacement:** separate attention, workload verdict counts, subject verdict counts and binding counts. Each query returns its panel’s final row shape. Target SQL appears below.

    **Delete:** `DETAIL`, `sets`, `wanted`, grouping flags and the mixed-result decoder.

13. **Home activity and observed summaries pack whole-range and bucket rows.**

    **Locations:** Integrated `H/overview.ts:207–233`, `:247–259`.

    Both use `GROUPING SETS`, a `whole` discriminator, and JavaScript separation.

    **Replacement:** one scalar/grouped summary query and one timeline query. Never average bucket percentiles to recover a range percentile.

    **Delete:** `whole` and mixed-row decoding.

14. **Service telemetry combines whole-Service and per-subject results, then reconstructs maps.**

    **Locations:** Integrated `H/overview.ts:312–383`; TASK-001 `H/overview.ts:320–413`.

    Integrated spans use two grouping shapes; Gateway uses four. TASK-001 adds `pageOthers`, classification flags, dense ranking, unioning two sources’ keys in JavaScript, sorting them, trimming maps, and custom `$map` JSON serialization.

    The extra “other subject” collection is driving a substantial new pagination mechanism beyond the mock’s declared-component table.

    **Replacement:** query Service totals independently. Query declared components by their bounded UID set. Show unattributed/other activity only as an explicitly approved panel, with ordinary pagination.

    **Delete:** `pageOthers`, `ServiceSubjects`, `subjectsJson`, `parseSubjects`, and cross-source cursor reconstruction.

15. **Model telemetry packs three unrelated tables with null padding.**

    **Location:** Integrated `H/overview.ts:401–412`.

    Spans, logs and metrics become one `UNION ALL` with `source` tags and dummy null columns. The decoder searches the three rows.

    **Replacement:** three concurrent scalar queries. Each failure belongs to its own source.

    **Delete:** `within`, source tags, padding and `of(source)`.

16. **Observe stat strips, facets, and trace summaries each have their own packing protocol.**

    **Locations:** Integrated `L/observe.ts:236–286`, `:316–369`, `:1098–1120`.

    Stat strips partition requests into synthetic “populations,” emit `s<i>` and `m<i>` columns, and filter buckets in JavaScript. Facets use grouping-set indexes, typed `f<i>` columns and window ranks. Trace summaries have a second SQL representation for the same panels and split whole/bucket rows.

    **Replacement:** one literal query per stat/timeline/facet. Multiple measures belonging to the same panel can share a row, such as p50 and p95.

    **Delete:** population grouping, `m<i>`, `facetValues`, `wholeRows`, and the duplicate portable-versus-packed trace SQL families.

17. **Verify discovery is a six-stage SQL program for independent panels.**

    **Locations:** Integrated `L/observe.ts:1552–1585`, `:1606–1652`; retained in VERIFY.

    `population → grouped → ranked → placed → counted → kept` multiplexes every facet and two timelines. JavaScript splits by facet index, rebuilds a `Map`, and sorts verifier ranks.

    **Replacement:** independent facet queries, one verdict timeline, and one Verifier timeline. The top-three-plus-other behavior is in the mock and should remain, but belongs in that one chart’s query or server projection—not a protocol shared with every facet.

    **Delete:** cross-panel `facet` tags and `discoveryRows`.

18. **Gateway Overview mixes five grouping shapes and marker rows.**

    **Locations:** Integrated `H/gateway.ts:68–93`, `:148–187`.

    Every call expands to a synthetic marker plus its usage entries. Counts, costs and percentiles filter on marker rows. Five grouping sets feed flags, repeated filters and maps in `shapeOverview`.

    This calculates percentiles for grouping shapes that do not display them. The task packet spends hundreds of lines defending alternatives within the one-scan constraint.

    **Replacement:** separate call totals, outcome timeline, latency timeline, model totals, tokens and costs. Only token queries need to unnest usage.

    **Delete:** null marker rows, `g_at/g_model/g_currency`, and `set(...)` decoding.

19. **Generic chart shaping aggregates, ranks and changes data.**

    **Locations:** Integrated `L/plot.ts:43–75`, `:90–103`; TASK-002 `L/observe.ts:1373–1400`.

    `timeSeries` sums duplicate instants, ranks series by totals, folds a tail into “other,” and sorts points. TASK-002 adds another folding implementation before this renderer.

    Summing arbitrary plotted values is not generally meaningful for latency, percentages or gauges. Open in Query can also expose rows different from those the chart displays.

    **Replacement:** queries return ordered, bounded series. The renderer groups rows into SVG lines without aggregation:

    ```ts
    for (const row of result.rows) {
      const key = String(row[seriesIndex]);
      let line = lines.get(key);
      if (!line) lines.set(key, (line = []));
      line.push({ x: parseInstant(row[timeIndex]), y: Number(row[valueIndex]) });
    }
    ```

    **Delete:** browser ranking, summation, tail folding and redundant sorting. Preserve explicit chart-specific “other” semantics where the mock requires them.

20. **Metric charts carry a query engine and an analytics reducer inside the UI package.**

    **Locations:** Integrated `L/observe.ts:601–630`, `:715–723`, `:825–845`, `:923–987`.

    Gauge/counter SQL is generated through closures and many CTEs. Latest/Max/Mean are repeated on every timeline row and deduplicated afterward. Histograms then rebuild groups, sum range distributions, estimate percentiles, and calculate summaries in TypeScript.

    **Replacement:** raw metric browsing remains a plain SELECT. Gauge charts can use the simple metric statement below. Counter rates and cumulative histogram differences require real OTLP semantics; keep those calculations at one server-owned metrics projection, returning separate timeline, summary and distribution shapes.

    **Delete:** UI-side `histogramWindows` analytics and repeated summary columns. Do not replace cumulative counters with `avg(value)` and call it equivalent.

21. **Service Charts over-fetches metric panels and folds cost in JavaScript.**

    **Locations:** Integrated `H/service-charts.ts:72–75`, `:95–104`, `:148–175`.

    A single metrics query reads every metric name and produces an arbitrary number of charts by filtering the same result once per name. The usage chart computes call cost alongside unnested tokens, then sums costs as JavaScript doubles.

    **Replacement:** bounded metric-name selection/configuration, one read per displayed metric, and a separate exact-decimal cost total grouped by currency.

    **Delete:** `metricCharts` splitting and `costTotal` reduction.

22. **RUM Performance uses conditional keys to multiplex unrelated panels.**

    **Locations:** Integrated `S/components/rum/sql.rs:94–151`.

    Vital, resource and view rows share a conditional grouping key, several aggregate stages and a window-rank protocol. `section` decides how to interpret each row. The query computes resource percentiles and vital/view bookkeeping in one program to keep a single scan.

    **Replacement:** independent vital, resource, support and sampling queries. Keep latest-per-view vital selection: it expresses actual domain behavior.

    **Delete:** `kind AS section` multiplexing, conditional grouping keys shared across kinds, and the “one scan” constraint.

23. **PostgreSQL administration views serialize independent page sections inside SQL.**

    **Locations:** Integrated `Q/gateway.rs:246–287`, `:327–399`; `S/components/gateway/service/views.rs`.

    Deployments, policies, currency, pricing models and an optional history drawer are assembled through nested JSON aggregates. Pricing additionally walks model keys recursively to avoid reading retained versions.

    **Replacement:** ordinary deployment rows with their credential join; a separate policy read; a separate bounded pricing history read; a bounded model listing. Compose typed sections in Rust.

    **Delete:** SQL JSON page envelopes and optional-history multiplexing.

    Preserve Gateway’s actual admission snapshot owner. Its consistency and caching responsibilities are different from UI page composition.

24. **Registry repository listings combine collection, total and derived display logic in a builder.**

    **Location:** Integrated `Q/cards/lookup.rs:367–442`.

    `list_repositories` assembles six stages, sorts version arrays to take their first element, calculates readiness, constructs the page, and attaches a count through an outer join so even an empty page returns a synthetic count row.

    **Replacement:** keep the necessary Repository/GitHub join at its server owner. Return ordinary repository rows. Count separately. Use a latest/selected version lookup rather than materializing sorted version arrays.

    **Delete:** synthetic empty-page count rows and dynamic page-envelope assembly.

25. **Principal directories perform correlated work per returned principal or role.**

    **Locations:** Integrated and PRINCIPALS `Q/auth/principal_directory.rs:50–75`; Integrated `Q/auth/roles.rs:58–70`; PRINCIPALS `Q/auth/principal_directory.rs:126–159`.

    Directory rows build JSON role arrays through correlated binding/membership queries. Role counts similarly run a correlated member-count expression for each role. PRINCIPALS’ access read combines account and all grants in one JSON result without grant pagination.

    **Replacement:** read a bounded principal/role page, then one set-based grants/count query for those IDs. An account drawer gets a bounded ordinary grant page.

    **Delete:** per-row correlated JSON role construction and unbounded grant envelopes.

    PRINCIPALS’ server-side summary counts and bounded issuer/operator pages are useful fixes. Keep them; splitting them back into full collection reads would regress the page.

26. **Saved analytics still has avoidable builder/tag machinery and unbounded collections.**

    **Locations:** Integrated `Q/analytics.rs:471–519`, `:526–546`, `:597–621`.

    Listing predicates are assembled through a QueryBuilder. `ASSET_QUERY_SQL` unions an opened asset and its pinned query dependencies with an `opened` discriminator. Revision and referencing lists use `fetch_all` without pagination.

    **Replacement:** fixed parameterized listing SQL; an exact asset read; a bounded dependency-revision read; paged revision/reference lists.

    **Delete:** the `opened` row discriminator and unbounded revision/reference collections.

    Keep execution concurrency, cancellation and source authorization. Those are functional requirements, not complexity introduced by query packing.

27. **Several identity reads have no explicit SQL ceiling or useful time bound.**

    **Locations:** Integrated `L/observe.ts:1860–1889`; `L/execution.ts:103–110`; PR-REVIEWS `L/execution.ts:114`.

    Waterfall and span-detail SQL lack `LIMIT`; span reads lack a time predicate. Drift history has only an upper bound. PR retained-history reads start at the epoch.

    Some callers pass transport row ceilings, but those do not make the SQL bounded or prove selective work.

    **Replacement:** SQL limits, exact IDs and trusted retained-time metadata where available. Preserve full-trace semantics: do not silently narrow a waterfall to the originating dashboard range. An identity-only read without trustworthy time metadata should be a documented exception with a row/byte ceiling, not an invented timestamp window.

    I did **not** find a UUID-bit timestamp heuristic in the audited UI TypeScript. The concrete heuristics are observation-time windows, clock slack and epoch-wide ranges.

28. **Tests require the clever implementation instead of observable behavior.**

    **Locations:** Integrated `H/ui-pages.test.ts:989–997`, `:1159`, `:2023–2035`; `H/ui-library.test.ts:308`, `:1504–1516`; `H/gateway.test.ts:119–128`; `S/components/rum/sql.rs:162`.

    Examples explicitly require grouping sets, a six-CTE regex, marker-row unnesting, a particular trace-membership subquery, or exactly one source scan. `supporting(...)` even identifies a support request by whether its SQL contains `GROUPING SETS`.

    **Replacement:** fixtures with unequal groups and known expected results, refusal isolation, correct filtering/order/pagination, and a documented statement ceiling at two population sizes.

    **Delete outright:** assertions requiring `GROUPING SETS`, specific CTE names, marker rows, or one scan across independent panels. Keep parameterization and meaningful query-budget assertions.

**Additional mock gaps and display changes**

These need explicit disposition alongside the SQL changes:

| Page | Actual difference |
|---|---|
| Home | `R/t/[tenantKey]/+page.svelte:114–116` shows generic Verifier failure counts. The mock’s action rows name the failed requirement and, for drift, the feature/score/threshold. Aggregation currently discards that detail. |
| Observe Overview | Integrated Service attribution counts roots of touching traces; TASK-002 counts Service entry spans. Neither is the mock’s straightforward root-by-stamped-Service population. |
| Verify | Failed-requirement facet/column and separate Repository facet are absent, as described above. |
| Service Charts | `H/service-charts.ts:54–105` has no built-in drift chart, although the mock has “Drift · PSI per feature.” It also adds a generated Custom metrics region. |
| Service Overview | Integrated `ServiceOverview.svelte:151–155` shows “other subject” and “no component” rows. TASK-001 adds pagination machinery for them. These should not silently expand the declared-component panel. |
| Model/Data | Latest-per-Verifier/requirement claims are made from a globally capped drift population. This is a missing-data problem, not merely different formatting. |
| Metric histograms | Open in Query exposes histogram intermediate rows; the displayed plots and summaries are computed afterward in TypeScript. It does not reproduce the displayed dataset directly. |

The implementation plan records approved deviations, including removal of Change Requests and Service Charts changes around `implementation-plan.md:476–479`. Preserve those decisions as recorded deviations; do not casually reintroduce removed workflows. Where the maintainer now wants exact mock restoration, revise the relevant ruling explicitly.

RUM and expiration have explicit no-mock rulings. Their existence alone is not unauthorized UI expansion.

**Target query sets**

These are the recommended replacement shapes. They are intentionally more statements than the packed implementations.

For Bifrost examples, `$1/$2` are the range. Optional Service/environment predicates are written directly. Apply the same explicit predicates to every applicable panel. Limits below are proposed display ceilings, with one extra row where needed to indicate continuation.

Scalar aggregates are already one-row results; they do not need a cosmetic `LIMIT 1`.

**Home**

Registry panels:

```sql
-- Cards by kind.
SELECT kind, count(*) AS versions
FROM wyrd.cards
WHERE data_tenant_id = wyrd.current_tenant()
  AND status NOT IN ('deleted', 'failed', 'expired')
GROUP BY kind
ORDER BY kind;

-- Recently registered.
SELECT card_uid, kind, name, version, created_at
FROM wyrd.cards
WHERE data_tenant_id = wyrd.current_tenant()
  AND status NOT IN ('deleted', 'failed', 'expired')
ORDER BY created_at DESC, card_uid DESC
LIMIT 6;
```

The registry owner must retain the viewer’s existing visibility restrictions. Service rows use the latest-family statement in finding 3.

```sql
-- Service request/error/p95 columns; bind the bounded visible Service UID set.
SELECT workload_card_uid, count(*) AS requests,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       percentile_cont(duration_nano, 0.95) AS p95
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND workload_card_uid IN ($3, $4)
GROUP BY workload_card_uid
ORDER BY workload_card_uid
LIMIT 12;

-- Service sparklines.
SELECT workload_card_uid,
       date_bin($3::interval, start_time_unix_nano) AS at,
       count(*) AS requests
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND workload_card_uid IN ($4, $5)
GROUP BY workload_card_uid, at
ORDER BY workload_card_uid, at
LIMIT 2400;

-- Service verification percentages.
SELECT workload_card_uid,
       count(*) FILTER (WHERE verdict = 'passed') AS passed,
       count(*) FILTER (WHERE verdict = 'failed') AS failed,
       count(*) FILTER (WHERE verdict = 'inconclusive') AS inconclusive,
       count(*) AS results
FROM bifrost.verification.results
WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz
  AND workload_card_uid IN ($3, $4)
GROUP BY workload_card_uid
ORDER BY workload_card_uid
LIMIT 12;

-- Requires your action.
SELECT workload_card_uid, subject_kind, subject_name, subject_version,
       subject_card_uid, verifier_card_uid, verifier_version,
       count(*) AS results,
       count(*) FILTER (WHERE verdict = 'failed') AS failed,
       max(ended_at) FILTER (WHERE verdict = 'failed') AS latest_failed
FROM bifrost.verification.results
WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz
GROUP BY workload_card_uid, subject_kind, subject_name, subject_version,
         subject_card_uid, verifier_card_uid, verifier_version
HAVING count(*) FILTER (WHERE verdict = 'failed') > 0
ORDER BY latest_failed DESC, verifier_card_uid
LIMIT 20;

-- Observe summary.
SELECT count(*) AS spans,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       percentile_cont(duration_nano, 0.95) AS p95
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz;

-- Observe timeline.
SELECT date_bin($3::interval, start_time_unix_nano) AS at,
       count(*) AS spans,
       count(*) FILTER (WHERE status_code = 2) AS errors
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
GROUP BY at
ORDER BY at
LIMIT 201;
```

The `IN` examples show two bound identities for readability; production binds the bounded visible set. That small placeholder-list operation does not justify a SQL-builder framework.

Action requirement details require a second bounded selected-result/output projection. Counts alone cannot reproduce the mock’s diagnostic sentences.

**Observe Overview**

| Panel | Target |
|---|---|
| Root statistics | One scalar aggregate |
| Requests chart | One grouped timeline |
| Error-rate chart | One grouped timeline |
| Latency chart | One grouped timeline |
| Services | Root grouping from finding 1; separate log/metric-only rows if retained by the approved mock |
| Error logs | One scalar total and one Service grouping |
| Recent failures | One ordered bounded SELECT |
| Selectors | Separate bounded value queries |
| Coverage | One grouping per signal source |

```sql
-- Root statistics.
SELECT count(*) AS requests,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       100.0 * count(*) FILTER (WHERE status_code = 2)
         / nullif(count(*), 0) AS error_rate,
       percentile_cont(duration_nano, 0.5) / 1e6 AS p50_ms,
       percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL OR deployment_environment = $4);

-- Requests.
SELECT date_bin($3::interval, start_time_unix_nano) AS at,
       deployment_environment, count(*) AS requests
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND ($4::text IS NULL OR service_name = $4)
  AND ($5::text IS NULL OR deployment_environment = $5)
GROUP BY at, deployment_environment
ORDER BY at, deployment_environment
LIMIT 2001;

-- Error rate.
SELECT date_bin($3::interval, start_time_unix_nano) AS at,
       100.0 * count(*) FILTER (WHERE status_code = 2)
         / nullif(count(*), 0) AS error_rate
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND ($4::text IS NULL OR service_name = $4)
  AND ($5::text IS NULL OR deployment_environment = $5)
GROUP BY at
ORDER BY at
LIMIT 201;

-- Latency.
SELECT date_bin($3::interval, start_time_unix_nano) AS at,
       percentile_cont(duration_nano, 0.5) / 1e6 AS p50_ms,
       percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND ($4::text IS NULL OR service_name = $4)
  AND ($5::text IS NULL OR deployment_environment = $5)
GROUP BY at
ORDER BY at
LIMIT 201;

-- Error-log statistic.
SELECT count(*) AS error_logs
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND severity_number >= 17
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL OR deployment_environment = $4);

-- Error logs beside Services.
SELECT service_name, service_version, deployment_environment,
       count(*) AS error_logs
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND severity_number >= 17
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL OR deployment_environment = $4)
GROUP BY service_name, service_version, deployment_environment
ORDER BY error_logs DESC, service_name, service_version,
         deployment_environment
LIMIT 201;

-- Recent failures: no DISTINCT.
SELECT encode(trace_id, 'hex') AS trace_id,
       encode(span_id, 'hex') AS span_id,
       name, service_name, deployment_environment,
       start_time_unix_nano, duration_nano, status_message
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL AND status_code = 2
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL OR deployment_environment = $4)
ORDER BY start_time_unix_nano DESC, trace_id, span_id
LIMIT 6;

-- Service choices from spans; equivalent independent reads serve logs/metrics.
SELECT service_name
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND service_name IS NOT NULL
GROUP BY service_name
ORDER BY service_name
LIMIT 201;

-- Environment choices from spans.
SELECT deployment_environment
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND deployment_environment IS NOT NULL
GROUP BY deployment_environment
ORDER BY deployment_environment
LIMIT 201;

-- Trace coverage.
SELECT service_name, service_version, deployment_environment,
       count(*) AS records, max(start_time_unix_nano) AS latest
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL OR deployment_environment = $4)
GROUP BY service_name, service_version, deployment_environment
ORDER BY service_name, service_version, deployment_environment
LIMIT 201;

-- Log coverage.
SELECT service_name, service_version, deployment_environment,
       count(*) AS records, max(time_unix_nano) AS latest
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL OR deployment_environment = $4)
GROUP BY service_name, service_version, deployment_environment
ORDER BY service_name, service_version, deployment_environment
LIMIT 201;

-- Metric coverage.
SELECT service_name, service_version, deployment_environment,
       count(*) AS points, max(time_unix_nano) AS latest
FROM bifrost.metrics.points
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL OR deployment_environment = $4)
GROUP BY service_name, service_version, deployment_environment
ORDER BY service_name, service_version, deployment_environment
LIMIT 201;
```

Selector results need an explicit continuation/search behavior when capped. Exact tenant-wide reporting-Service counts must be separate server aggregates; do not infer them from these display pages.

Combining already aggregated coverage rows by identity is a small presentation join. Repeatedly rebuilding those maps and treating the resulting capped union as a complete population is the defect.

**Service Overview and Model**

The Card supplies metadata, components, bindings, declaration and relationships. Those panels do not need telemetry queries.

```sql
-- Service request/p95 panel.
SELECT count(*) AS requests,
       percentile_cont(duration_nano, 0.95) AS p95
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND workload_card_uid = $3 AND parent_span_id IS NULL;

-- Service span/error figures.
SELECT count(*) AS spans,
       count(*) FILTER (WHERE status_code = 2) AS errors
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND workload_card_uid = $3;

-- By declared component.
SELECT subject_card_uid, count(*) AS spans,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       percentile_cont(duration_nano, 0.95) AS p95
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND workload_card_uid = $3
  AND subject_card_uid IN ($4, $5)
GROUP BY subject_card_uid
ORDER BY subject_card_uid
LIMIT 201;

-- Component verification.
SELECT subject_card_uid,
       count(*) FILTER (WHERE verdict = 'passed') AS passed,
       count(*) FILTER (WHERE verdict = 'failed') AS failed,
       count(*) AS results
FROM bifrost.verification.results
WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz
  AND workload_card_uid = $3
  AND subject_card_uid IN ($4, $5)
GROUP BY subject_card_uid
ORDER BY subject_card_uid
LIMIT 201;

-- Binding verification.
SELECT binding_id, verifier_card_uid, subject_card_uid,
       count(*) FILTER (WHERE verdict = 'passed') AS passed,
       count(*) FILTER (WHERE verdict = 'failed') AS failed,
       count(*) AS results
FROM bifrost.verification.results
WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz
  AND workload_card_uid = $3
GROUP BY binding_id, verifier_card_uid, subject_card_uid
ORDER BY binding_id, verifier_card_uid, subject_card_uid
LIMIT 201;

-- Model telemetry: spans.
SELECT count(*) AS spans,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       percentile_cont(duration_nano, 0.95) AS p95
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND subject_card_uid = $3;

-- Model telemetry: logs.
SELECT count(*) AS logs
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND subject_card_uid = $3;

-- Model telemetry: metric points.
SELECT count(*) AS points
FROM bifrost.metrics.points
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND subject_card_uid = $3;
```

Service error logs use the Overview error-log scalar with `workload_card_uid = $3`. Attention uses the Home attention statement with that same explicit workload predicate.

Service Gateway panels use the Gateway statements below, grouped by `subject_card_uid` for the bounded declared-component set where necessary.

**Model/Data drift and Service drift chart**

Use one bounded report read for the selected exact drift binding/Verifier; one history statement for the selected check:

```sql
SELECT r.execution_id, r.verifier_card_uid, r.binding_id,
       r.ended_at, r.window_start, r.window_end,
       to_json(o.output) AS output
FROM bifrost.verification.results r
JOIN bifrost.verification.execution_outputs o
  ON o.result_id = r.result_id AND o.ended_at = r.ended_at
WHERE r.ended_at >= $1::timestamptz
  AND r.ended_at < $2::timestamptz
  AND o.ended_at >= $1::timestamptz
  AND o.ended_at < $2::timestamptz
  AND r.verifier_card_uid = $3 AND r.binding_id = $4
ORDER BY r.ended_at DESC, r.result_id DESC
LIMIT 30;
```

The result/output join is necessary with the current storage contract. It is not replaceable by stamped Service columns because the feature scores live in the output. Decode the typed report once; do not generate a CASE expression for every feature × possible requirement position as VERIFY’s `S/verification/inputs.rs:1135–1148` does.

Latest-per-Verifier across a bounded Data baseline page needs a latest-per-key query at this owner, not a global `LIMIT 30`. That is a legitimate domain selection, not span-identity deduplication.

**Service Charts**

| Panel | Target statement |
|---|---|
| Verification by verdict | Group results by bucket and verdict |
| Drift | The selected drift report/history read above |
| Tokens | Unnest token usage only |
| Cost legend | Separate decimal total per currency |
| Signals | Independent span/log bucket reads |
| Custom metric | One configured/selected metric query |
| Declared/saved chart | Its authored parameterized query, with existing server population enforcement |

```sql
SELECT date_bin($3::interval, ended_at) AS at,
       verdict, count(*) AS results
FROM bifrost.verification.results
WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz
  AND workload_card_uid = $4
GROUP BY at, verdict
ORDER BY at, verdict
LIMIT 1000;

SELECT date_bin($3::interval, start_time_unix_nano) AS at,
       count(*) AS spans
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND workload_card_uid = $4
GROUP BY at
ORDER BY at
LIMIT 201;

SELECT date_bin($3::interval, time_unix_nano) AS at,
       count(*) AS logs
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND workload_card_uid = $4
GROUP BY at
ORDER BY at
LIMIT 201;

-- Gauge chart, not a substitute for counter-rate semantics.
SELECT date_bin($3::interval, time_unix_nano) AS at,
       avg(coalesce(double_value, CAST(int_value AS DOUBLE))) AS value
FROM bifrost.metrics.points
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND workload_card_uid = $4 AND metric_name = $5
  AND metric_type = 'gauge'
GROUP BY at
ORDER BY at
LIMIT 201;
```

Retain the approved union population of workload and declared subjects for Service Charts where its contract requires it. Write that predicate explicitly or retain the existing server enforcement; do not silently reduce the population to workload alone.

**Gateway Overview, Service usage and Controls**

```sql
-- Range totals.
SELECT count(*) AS requests,
       count(*) FILTER (WHERE outcome = 'failed') AS failed,
       count(*) FILTER (WHERE refused) AS refused
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz
  AND ($3::text IS NULL OR requested_deployment = $3);

-- Request timeline.
SELECT date_bin($3::interval, started_at) AS at,
       outcome, refused, count(*) AS requests
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz
  AND ($4::text IS NULL OR requested_deployment = $4)
GROUP BY at, outcome, refused
ORDER BY at, outcome, refused
LIMIT 2001;

-- Latency timeline.
SELECT date_bin($3::interval, started_at) AS at,
       percentile_cont(
         date_part('epoch', terminal_at) - date_part('epoch', started_at),
         0.5) AS p50,
       percentile_cont(
         date_part('epoch', terminal_at) - date_part('epoch', started_at),
         0.95) AS p95
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz
  AND ($4::text IS NULL OR requested_deployment = $4)
GROUP BY at
ORDER BY at
LIMIT 201;

-- Model rows: usage entries do not multiply calls.
SELECT requested_deployment,
       requested_model['model'] AS model,
       count(*) AS requests,
       count(*) FILTER (WHERE outcome = 'failed') AS failed,
       count(*) FILTER (WHERE refused) AS refused,
       percentile_cont(
         date_part('epoch', terminal_at) - date_part('epoch', started_at),
         0.95) AS p95
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz
  AND ($3::text IS NULL OR requested_deployment = $3)
GROUP BY requested_deployment, requested_model['model']
ORDER BY requests DESC, requested_deployment, model
LIMIT 201;

-- Costs: exact decimal, currencies separate.
SELECT currency, sum(CAST(cost AS DECIMAL(38, 12))) AS amount
FROM bifrost.gateway.calls
WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz
  AND ($3::text IS NULL OR requested_deployment = $3)
  AND cost IS NOT NULL
GROUP BY currency
ORDER BY currency
LIMIT 101;

-- Token timeline: only this read expands usage.
SELECT date_bin($3::interval, started_at) AS at,
       u['dimension'] AS dimension,
       sum(CAST(u['quantity'] AS DECIMAL(38, 12))) AS tokens
FROM (
  SELECT started_at, unnest(usage) AS u
  FROM bifrost.gateway.calls
  WHERE started_at >= $1::timestamptz
    AND started_at < $2::timestamptz
    AND ($4::text IS NULL OR requested_deployment = $4)
) amounts
WHERE u['unit'] = 'tokens'
GROUP BY at, u['dimension']
ORDER BY at, dimension
LIMIT 2001;
```

The nested requested-model/usage fields above are genuine payload fields; they are not substitutes for existing stamped Service/subject dimensions.

For Service usage, add `workload_card_uid = $n`; for By component, group on `subject_card_uid`. The month’s unpriced scalar can remain a separate read using the current owner’s exact unpriced predicate.

Gateway administration:

```sql
SELECT d.name, d.deployment, c.state AS credential_state
FROM wyrd.gateway_provider_deployments d
LEFT JOIN wyrd.gateway_provider_credentials c
  ON c.data_tenant_id = d.data_tenant_id
 AND c.name = d.credential_name AND c.provider = d.credential_provider
WHERE d.data_tenant_id = wyrd.current_tenant()
  AND d.name > $1
ORDER BY d.name
LIMIT $2;

SELECT fallback, governance, capture
FROM wyrd.gateway_policies
WHERE data_tenant_id = wyrd.current_tenant();

SELECT entry, active, effective_at
FROM wyrd.gateway_model_pricing
WHERE data_tenant_id = wyrd.current_tenant()
  AND deployment = $1 AND model = $2 AND effective_at < $3
ORDER BY effective_at DESC
LIMIT $4;
```

**Observe traces, spans, logs and metrics**

Each list is one ordinary bounded SELECT. Each facet is one grouped SELECT. Each timeline is its own grouped SELECT. Keep the existing cursor semantics where required.

```sql
-- Root trace list.
SELECT start_time_unix_nano, name, service_name, service_version,
       deployment_environment, duration_nano, status_code,
       encode(trace_id, 'hex') AS trace_id,
       encode(span_id, 'hex') AS span_id
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1::timestamptz
  AND start_time_unix_nano < $2::timestamptz
  AND parent_span_id IS NULL
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL OR deployment_environment = $4)
ORDER BY start_time_unix_nano DESC, trace_id, span_id
LIMIT 51;

-- Log list.
SELECT time_unix_nano, observed_time_unix_nano, wyrd_request_id,
       severity_number, severity_text, service_name, body_text
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND ($3::text IS NULL OR service_name = $3)
  AND ($4::text IS NULL OR deployment_environment = $4)
ORDER BY time_unix_nano DESC, observed_time_unix_nano, wyrd_request_id
LIMIT 51;

-- One facet.
SELECT service_name, count(*) AS records
FROM bifrost.logs.records
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
GROUP BY service_name
ORDER BY records DESC, service_name
LIMIT 11;

-- Raw metric points.
SELECT time_unix_nano, metric_name, metric_type, unit,
       CAST(int_value AS VARCHAR) AS int_value, double_value
FROM bifrost.metrics.points
WHERE time_unix_nano >= $1::timestamptz
  AND time_unix_nano < $2::timestamptz
  AND metric_name = $3
ORDER BY time_unix_nano DESC
LIMIT 51;
```

A trace’s span/error counts genuinely require trace identity. One bounded set query for displayed traces is reasonable; stamped Service columns do not answer “how many spans belong to this exact trace.” Do not confuse that with Overview’s unnecessary trace-membership join.

Expose all six stamped dimension filters consistently. `L/schemas.ts:247–250` and `:315–322` currently omit the stamped subject label trio from spans/logs/metrics filter lists.

**Verify and execution detail**

The mock includes accepted-but-unfinished executions, lifecycle status, selected results and failed requirements. **A SELECT from `verification.results` alone cannot implement it.** `bifrost.verification.executions` is not a physical table in this checkout.

The present `L/schemas.ts:268–285` embeds lifecycle reconstruction inside a UI “table” string. Move this to the existing verification server owner as one homogeneous execution-row projection. Preserve selected-checkpoint semantics and direct executions. Do not introduce another durable table just to simplify a page.

The target reads are:

| Panel | Read |
|---|---|
| Execution list | One filtered, ordered execution projection, `LIMIT 51` |
| Each facet | One grouped query over that projection, `LIMIT 11` |
| Verdict timeline | One bucket/verdict grouping |
| Verifier timeline | One bucket/Verifier grouping, including the mock’s explicit other-series rule |
| Exact execution | Existing authorized inspection, selected sections only |
| Session members | One bounded member-summary page |
| Drift inspector | Bounded binding history above |
| Output preview | One selected publication, bounded bytes |

The output-facing SQL is straightforward once that owner supplies the homogeneous relation:

```sql
SELECT date_bin($3::interval, recorded_at) AS at,
       verdict, count(*) AS executions
FROM execution_rows
WHERE recorded_at >= $1::timestamptz
  AND recorded_at < $2::timestamptz
GROUP BY at, verdict
ORDER BY at, verdict
LIMIT 1000;
```

`execution_rows` here denotes the owner’s derived relation, **not a proposed new Bifrost table**. The full literal definition must be settled at that owner before this part is implementation-ready. Hiding the current SQL behind a new UI helper would not fix ownership.

**Repositories and PR page**

Repository declaration/bindings/version panels read the registry. Activity reads the execution projection with exact Repository predicates.

PR history:

```sql
SELECT generation, observed_at, head_sha, title, full_name,
       admission_cause, repository_policy_ref, request_key, delivery_id,
       cardinality(frozen_members) AS member_count
FROM bifrost.github.pull_request_reviews
WHERE host = $1 AND repository_id = $2 AND pr_number = $3
  AND observed_at >= $4::timestamptz
  AND observed_at < $5::timestamptz
  AND (observed_at < $6::timestamptz
       OR (observed_at = $6::timestamptz AND generation < $7))
ORDER BY observed_at DESC, generation DESC
LIMIT 51;

-- Current generation: independent of history continuation.
SELECT generation, observed_at, head_sha, title, full_name,
       admission_cause, repository_policy_ref
FROM bifrost.github.pull_request_reviews
WHERE host = $1 AND repository_id = $2 AND pr_number = $3
  AND observed_at >= $4::timestamptz
  AND observed_at < $5::timestamptz
ORDER BY observed_at DESC, generation DESC
LIMIT 1;

-- Exact selected generation, using its linked observation day.
SELECT generation, observed_at, head_sha, title, full_name,
       admission_cause, repository_policy_ref, frozen_members
FROM bifrost.github.pull_request_reviews
WHERE host = $1 AND repository_id = $2 AND pr_number = $3
  AND observed_at >= $4::timestamptz
  AND observed_at < $5::timestamptz
  AND generation = $6
LIMIT 1;
```

Frozen membership must then be paged at the owner rather than returned as an unbounded nested response. The selected member page uses one batch of execution IDs against the execution projection. There is no reason to union these three result shapes.

**RUM**

Keep application lookup and authorization once per request. Separate panels:

```sql
-- Sessions.
SELECT session_id, min(client_time) AS started_at,
       max(client_time) AS ended_at,
       count(*) FILTER (WHERE kind = 'view') AS views,
       count(*) FILTER (WHERE kind = 'error') AS errors
FROM bifrost.rum.events
WHERE application_id = $1
  AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz
GROUP BY session_id
ORDER BY ended_at DESC, session_id
LIMIT 101;

-- Errors.
SELECT error_type, message, count(*) AS occurrences,
       count(DISTINCT session_id) AS sessions,
       max(ingested_at) AS last_seen
FROM bifrost.rum.events
WHERE application_id = $1
  AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz
  AND kind = 'error'
GROUP BY error_type, message
ORDER BY occurrences DESC, last_seen DESC
LIMIT 101;

-- Vital p75: latest sample per view is actual domain selection.
SELECT name, percentile_cont(latest, 0.75) AS p75, count(*) AS views
FROM (
  SELECT view_id, name,
         last_value(value ORDER BY client_time, sequence) AS latest
  FROM bifrost.rum.events
  WHERE application_id = $1
    AND ingested_at >= $2::timestamptz
    AND ingested_at < $3::timestamptz
    AND kind = 'vital'
  GROUP BY view_id, name
) latest_views
GROUP BY name
ORDER BY name
LIMIT 10;

-- Slow resources.
SELECT name, method, count(*) AS requests,
       percentile_cont(duration_ms, 0.75) AS p75,
       count(*) FILTER (WHERE outcome <> 'ok' OR status_code >= 500)
         AS failures
FROM bifrost.rum.events
WHERE application_id = $1
  AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz
  AND kind = 'resource'
GROUP BY name, method
ORDER BY p75 DESC, name, method
LIMIT 101;

-- Sampling.
SELECT sample_rate, count(*) AS views
FROM bifrost.rum.events
WHERE application_id = $1
  AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz
  AND kind = 'view'
GROUP BY sample_rate
ORDER BY sample_rate
LIMIT 17;

-- Session drawer.
SELECT event, release, environment, sample_rate, ingested_at
FROM bifrost.rum.events
WHERE application_id = $1 AND session_id = $2
  AND ingested_at >= $3::timestamptz AND ingested_at < $4::timestamptz
ORDER BY sequence, client_time
LIMIT 10001;
```

Support counts get their own scalar aggregate. `count(DISTINCT session_id)` is meaningful session counting, not hiding duplicate events.

**Settings, saved analytics, Usage, Performance and audit**

| Page/panel | Target |
|---|---|
| People/Service accounts | One bounded directory SELECT; one grants read for displayed IDs; separate status counts |
| Roles | One bounded role SELECT; one `GROUP BY role_id` membership-count read |
| Account drawer | Exact account plus a bounded grant page |
| Secrets | Independent bounded provider/operator/issuer lists; filter secret-bearing issuers in SQL |
| Gateway Pricing | Bounded models; exact selected-model history separately |
| Saved dashboards | Bounded metadata list; exact definition; each panel’s authored query |
| Query | Submitted SQL plus existing bounds/governance; do not rewrite user-authored SQL merely to resemble built-ins |
| Query history | Bounded profile-history SELECT |
| Usage ingress chart | One time/source aggregate |
| Usage storage | Existing authoritative snapshot/object-inventory accounting |
| Performance | Existing metrics backend per panel; one independent bounded trace search |
| Audit | Query surface; there is no standalone audit page in the inspected route tree |

Examples of the ordinary PostgreSQL shapes:

```sql
SELECT id, name, permissions, description
FROM wyrd.auth_roles
WHERE data_tenant_id = wyrd.current_tenant() AND name > $1
ORDER BY name
LIMIT $2;

SELECT id, role_id, user_id, service_account_id, group_id, scope, source
FROM wyrd.auth_role_bindings
WHERE data_tenant_id = wyrd.current_tenant()
  AND (user_id = $1 OR service_account_id = $1)
  AND id > $2
ORDER BY id
LIMIT $3;

SELECT revision, title, description, definition, created_by, created_at
FROM wyrd.analytics_asset_revisions
WHERE data_tenant_id = wyrd.current_tenant()
  AND asset_id = $1 AND revision < $2
ORDER BY revision DESC
LIMIT $3;
```

Group-derived grants remain part of access semantics and should be read as one ordinary homogeneous branch/set at the auth owner. Do not remove inheritance to shorten SQL.

Usage’s `S/components/usage/service.rs:291` contains delivery-identity `DISTINCT`, with an explicit delayed-replay rationale. Flag and verify that owner-level guarantee before deleting it: changing accounting totals is materially different from removing Overview’s span dedup workaround.

Performance’s `S/components/platform/telemetry/traces.rs:606–611` uses `qualifies`, `touches` and window rows to find traces containing subsystem work. That relationship can require trace identity; Service stamps alone do not identify which internal subsystem a trace touched. Keep this at the telemetry owner and prefer separate bounded qualifying-ID and representative-row reads over a general flag-based page-query pattern.

**Why this happened**

The causal instructions are explicit:

- **`implementation-plan.md:392–400`:** “no implementation is approved until the UI is optimized,” “combines same-table/range reads,” and query-count proof. This made statement reduction an approval requirement.
- **`review/ui-performance-audit/TASK-002.md:76–80`:** requires one grouped spans read with tagged/projection rows, one common dataset for all three saved trends, and replacement of five reads with three.
- **`review/ui-performance-audit/UNOWNED.md:208`:** explicitly recommends tagged list/facet/chart branches, targets one SQL statement, and says **“no per-panel reads.”**
- **`review/ui-performance-audit/TASK-008.md:89`:** requires one SQL execution with conditional aggregates and tagged result sections.
- **`tasks/TASK-005-gateway.md:588–696`:** evaluates alternatives under a retained one-scan constraint, including multiplying each call into five set-index rows.
- **`implementation-plan.md:544`:** the PR ruling prescribes one joined Bifrost query plus an optional pin. That directly encourages the PR assembly query.
- **`AGENTS.md:203–210`:** requires fixed statement counts, two-size capture and an EXPLAIN showing an intended index “without a sort or full scan.” Applied literally to analytical GROUP BY/percentile/ranked pages, that encourages engine work and SQL contortions instead of a reasonable panel budget.

The newly present, untracked `design/closeout.md:50–63` also records the orchestration prompts’ “fewest round trips and SQL statements” wording. Treat it as corroborating proposal text; the committed review records above independently establish the pressure.

“Any per-row request is a defect” is sound when it means N+1. The mistake was extending that to “independent panels may not issue independent queries.” Repeated FIX_REQUIRED rounds then preserved the wrong target, while tests made the SQL structure harder to remove.

**Exact wording changes**

Replace plan hard rule 2 with:

> Each built-in page panel uses a plain parameterized read over its owning source. Put selection predicates in WHERE and use Bifrost’s stamped columns where available. Use GROUP BY, date_bin, ORDER BY and bounded results as the panel requires. One query per panel is acceptable. Do not combine independent panels through GROUPING SETS, row-kind flags, CASE-selected shapes, or tagged result sets that application code splits. Run independent reads concurrently. A page’s read budget is a ceiling independent of displayed row count, not a target to minimize.

Replace the AGENTS read-budget paragraph with:

> Reads have explicit budgets for requests, statements, sequential waves, result rows and bytes. Budgets must not grow through per-row requests or by replaying previously visited pages. One simple statement per panel is preferred to packed SQL. Verify the budget at two result sizes. EXPLAIN checks must establish appropriate tenant/identity restriction and time-partition pruning; analytical grouping, ordered aggregates and intentional sorts are allowed. Reject unexpected scans or sorts that violate the declared workload budget.

Add under Code:

> UI SQL must not repair suspected storage guarantees through identity deduplication, DISTINCT, guessed timestamp windows, or payload searches for stamped dimensions. Prove the failure at the owning storage/server component and correct it there. Domain grouping and latest-per-key selection are allowed when they express the displayed behavior.

Add to every affected task packet:

> Before implementation, list each mock panel, its displayed fields, its source, and its literal target SQL or existing owner API. Name result and time bounds. Record approved mock deviations separately. Implement this query set; reducing its statement count is not an acceptance criterion.

Replace the offending review targets with:

> Initial load, filter changes and refresh may execute the declared independent panel queries. List continuation reads only the list. A finding must identify incorrect results, missing mock behavior, violated bounds, growing work, or material maintenance complexity, and show the simplest replacement. Statement-count reduction alone is not a finding.

Replace SQL-structure tests with:

> Tests assert displayed results, source isolation, selection semantics, ordering, continuation and the approved budget ceiling. They must not require GROUPING SETS, CTE names, tagged rows, marker records, or a shared scan across independent panels.

The first simplification pass should delete the packing protocols and their structural tests. Preserve the approved PR generation table, Oracle correctness fixes, tenant enforcement, bounded member APIs, and exact metric/accounting semantics. Those solve actual system requirements.