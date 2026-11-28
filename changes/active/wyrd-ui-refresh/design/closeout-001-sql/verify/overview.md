# Verify overview

Status: existing agreements plus proposals requiring approval.

Approved/implemented: shared execution selection, separate charts and per-field facets.
Approved for closeout (maintainer: "Agree. Follow our pagination standards"):
the execution-list query below, listing every matching execution with standard
cursor pagination. Also approved: the Executions chart query below, including
range-start bin anchoring; and the By Verifier chart retaining the top three
plus Other under the same filters and range-start anchoring. Non-PR per-field
facet SQL/filter behavior and on-open scheduling are approved below. PR metadata enrichment and independent section loading are approved below.


## Approval status

The execution list, both charts, facet queries/loading, independent section
loading and PR metadata join have been agreed individually. These are design
approvals, not claims of completed production implementation or runtime proof.
Shared-source proposed projections remain identified in verify/README.md;
this page does not authorize unrelated execution-detail changes.

### Current views and reads

Owner: verify/+page.server.ts → verifyInputs → loadRecordTable / verifySupport.

| View | Current source/read | Current state |
|---|---|---|
| Execution rows | One list query over the shared execution source | Default 50; Show more re-reads prefixes of 100, 150 … up to 500 |
| Executions chart | One time/verdict aggregate over the same source | Already separate and simplified |
| By Verifier chart | One ranked time/Verifier aggregate, top 3 plus Other | Already separate; ranking serves the existing legend |
| Facet rail | One GROUP BY query per field, 8 fields | Already split into plain queries, but all eight load eagerly |
| WHERE display | Typed facet filters rendered as text | Read-only; no additional SQL query or new free-form language |
| Verifier labels | One bounded cards.lookup for visible/chart/facet UIDs | Already batched, not one Card read per execution |

Current ceiling: 11 Bifrost reads (list + 2 charts + 8 facets) and one Card
lookup. Initial HTML awaits the combined supporting load. Pagination/sort/group
are separate from the filter population.

### Shared source

Use the [shared execution source](README.md#keep-the-shared-execution-calculation).
It is SQL composition over existing tables, not a persisted table or a new API.

### Agreed execution-list query and standard pagination

User journey: browse matching executions newest first, then open the exact
execution selected. Do not collapse to one execution per Verifier.

Use existing RecordTable/listQuery pagination, cursor validation, sort handling
and URL navigation. Do not implement a Verify-specific paginator. The SQL below
shows the default order; existing supported sorts retain their cursor columns,
null ordering and deterministic execution-ID tie. Preserve the resolved absolute
time range and filters across pages. Request one row beyond the page size to
establish continuation; never use SQL OFFSET or growing-prefix reads. The page
size here is 50 (51 fetched). Pagination changes only the list; changing filters
or the range resets pagination and refreshes rows, charts and facets together.

First page:

```sql
SELECT recorded_at, verifier_card_uid, subject_name, run_id, group_id,
       service_name, status, verdict, execution_id
FROM executions
WHERE TRUE
  /* identical compiled typed filters */
ORDER BY recorded_at DESC, execution_id ASC
LIMIT 51;
```

Next page, with the same filters and range ($3 is the last row's timestamp;
$4 is its execution ID):

```sql
SELECT recorded_at, verifier_card_uid, subject_name, run_id, group_id,
       service_name, status, verdict, execution_id
FROM executions
WHERE (recorded_at < $3::timestamptz
       OR (recorded_at = $3::timestamptz AND execution_id > $4))
  /* identical compiled typed filters */
ORDER BY recorded_at DESC, execution_id ASC
LIMIT 51;
```

Read 51, display 50 and use the extra row for continuation. Keep the existing
orderKeys/beyond owner for reverse pages and user-selected sorts, including
its null handling and execution-ID tie. Existing TIES.executions and list
input schemas already support this; wire the host instead of inventing an API.
Changing range/filter/sort resets the cursor. Do not silently gather all pages.
Keep grouping as arranging the fetched rows; it does not query aggregate verdicts.
Replace the growing-prefix/500-row navigation with real pages. The footer may
continue to use the full status-facet counts; a next-page link does not wait
for those counts because its probe row already proves continuation.

### Agreed Executions chart query

Here $3 is the bucket interval. Use the existing no-verdict display sentinel;
NULL is not a fourth recorded verdict. Its label/color remain presentation.

```sql
SELECT date_bin($3::interval, recorded_at, $1::timestamptz) AS at,
       coalesce(verdict, 'no verdict') AS verdict, count(*) AS executions
FROM executions
WHERE TRUE
  /* identical compiled typed filters */
GROUP BY 1, 2
ORDER BY at, verdict;
```

Approved by the maintainer ("Agree"): anchor bins to the selected range start
to prevent an extra boundary bucket. Retain the
existing whole-second bucket sizing for at most 48 bars. Counts are SQL counts;
do not filter only the list or derive this chart from displayed rows.

### Agreed By Verifier chart query

Approved by the maintainer ("Agree"): retain the existing top-three-plus-Other
behavior, same shared filters and range, and range-start bin anchoring. This is
one chart query, not a mixed-panel query.
Prefix the same executions source to these CTEs (continuing the WITH list).
The aliases place/verifiers support the existing legend's identity/count;
they are not tags used to split unrelated panels.

```sql
, counts AS (
  SELECT date_bin($3::interval, recorded_at, $1::timestamptz) AS at,
         verifier_card_uid AS verifier, count(*) AS executions
  FROM executions
  WHERE TRUE
    /* identical compiled typed filters */
  GROUP BY 1, 2
), totals AS (
  SELECT verifier, sum(executions) AS n FROM counts GROUP BY verifier
), ranked AS (
  SELECT verifier,
         row_number() OVER (ORDER BY n DESC, verifier) AS place,
         count(*) OVER () AS verifiers
  FROM totals
)
SELECT c.at,
       CASE WHEN r.place <= 3 THEN c.verifier END AS verifier,
       CASE WHEN r.place <= 3 THEN r.place END AS place,
       max(r.verifiers) AS verifiers, sum(c.executions) AS executions
FROM counts c JOIN ranked r ON r.verifier = c.verifier
GROUP BY c.at,
         CASE WHEN r.place <= 3 THEN c.verifier END,
         CASE WHEN r.place <= 3 THEN r.place END
ORDER BY c.at, place;
```

Keep this calculation rather than introduce separate ranking/Other queries or
rank/filter executions in JavaScript. It is already implemented and previously
behavior-tested. Range-start bin anchoring is approved for implementation; it is not yet applied
to the production query.

### Agreed facet queries and loading policy

Approved by the maintainer ("Agree"): one plain GROUP BY/count query per
non-PR facet, using all active typed filters (including its own), the shared
range and no list cursor. Return 11/show 10, keep selected values visible even
outside those ten, and refresh rows, both charts and facet counts after a
filter change. The PR facet's metadata join and eager/on-open scheduling are
separate decisions, both now approved below.

Concrete example:

```sql
SELECT status AS value, count(*) AS n
FROM executions
WHERE TRUE
  /* identical compiled typed filters */
GROUP BY status
ORDER BY n DESC, value
LIMIT 11;
```

The same statement shape substitutes exactly one allowlisted field: status,
verdict, verifier_card_uid, service_name, subject_name, run_id or group_id.
The eighth field, pull_request, uses the approved optional PR source below. Return 11,
show 10 and indicate more. Retain selected values from state even when outside
the top values; do not inject ordering flags into SQL. Do not omit an active
filter from one facet unless that behavior is explicitly approved.

Approved by the maintainer ("Agree"): open status/verdict by default and load
their counts initially, then load each remaining field on
expansion through the existing FacetRail/ui-load capability. No new backend
endpoint. A filter/range change refreshes every open facet and both charts;
closed facet results are invalidated and refreshed on reopening. Active filters
remain applied when their facet is closed. This is approved for implementation,
not already implemented.
Per-facet failures should stay with that facet; loadFacetRail currently lets
one refused field replace the whole rail.

### Agreed PR metadata join and facet query

Approved by the maintainer ("Agree"): remove pull_request/review_set/head/policy
derivation from inputs JSON after
CLOSE-001 installs the flat PR table. Preserve the existing exposed filter and
column names by deriving them from metadata only when requested:

```sql
SELECT e.*,
       p.repository_policy_ref['name'] || '#' || CAST(p.pr_number AS VARCHAR)
         AS pull_request,
       p.generation AS review_set, p.head_sha AS head,
       p.repository_policy_ref['name'] || '@' ||
         p.repository_policy_ref['version'] AS policy
FROM executions e
LEFT JOIN bifrost.github.pull_request_reviews p
  ON p.execution_id = e.execution_id
 AND p.verifier_card_uid = e.verifier_card_uid;
```

For the PR facet, name this SQL projection pr_executions and run:

```sql
SELECT pull_request AS value, count(*) AS n
FROM pr_executions
WHERE TRUE
  /* identical compiled typed filters */
GROUP BY pull_request
ORDER BY n DESC, value
LIMIT 11;
```

pr_executions is composed SQL, not another persisted table. This projection is
the source only for a PR facet/filter/group/column that needs it; its typed filters are applied to this projection. Unfiltered default
execution rows, verdict/status facets and charts do not read the PR table.
When a PR filter is active, all panels use it; a denied metadata source is an
error for that filtered read, never permission to silently drop the filter.
The existing Repository-family/number filter spelling is preserved for old
UI state; navigation uses the stored host/repository ID/number and generation,
not a parsed display string. No new filter field or PR-aware engine state.
Exact identity-based metadata lookup is not restricted to a guessed input-time
window. Measure the join/pruning; do not claim LIMIT bounds its scanning work.

### Agreed loading and read budget

For O open facets, 0 ≤ O ≤ 8: 1 list + 2 charts + O facet statements; at most
one bounded cards.lookup for names. With the approved two default-open facets: 5
Bifrost + 1 Card operation. With all facets open: existing 11 + 1 ceiling.
Page navigation reads one 51-row list page; it does not refresh unchanged
charts/facets/names. On a filter change, every visible section uses the new
selection; stale responses cannot replace it. Keep server/session authorization.

Approved by the maintainer ("Agree"): execution rows, each chart and each
open facet render independently as their read finishes, with section-local
loading/error states. A failed chart does not block rows, and a failed facet
does not replace the whole rail. Range/filter changes use one resolved selection
for every section; existing cancellation/stale-response handling prevents old
results replacing the new selection. List pagination reloads only the list.
Reuse existing SvelteKit/load/cancellation machinery; no new endpoint, SQL or
additional read is introduced by independent rendering.

Initial page loading must expose independent section promises rather than
await verifySupport's whole response before returning HTML. Existing client
support routes/ui-load can serve selected panels; do not add a server API.
SQL simplification does not authorize combining both chart panels again.


## Implementation evidence required

Use existing tests for accepted-result selection, applicable filters, cursor
boundaries and permission failures. Capture row-independent statement budgets
at 1 and 50 rows; verify Bifrost range/identity pruning with existing evidence.
No new SQL in this proposal was executed: the local backend probe failed with
transport down. No production changes are authorized by this document alone.

## SvelteKit navigation

Follow the [shared loading/preloading contract](../README.md#sveltekit-loading-and-hover-preloading).
Use internal links and existing authenticated route loads so hovering a specific
execution, PR or page link preloads that destination. Do not fetch all linked
rows eagerly. The approved SQL and per-load budgets remain unchanged.
