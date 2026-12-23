# Verify overview

Status: page read contract agreed; implementation and verification pending.

On 2026-12-01 the maintainer ruled individual-requirement filtering unnecessary
for this closeout. Discovery retains existing Status/Verdict filters; add no
Failed requirement facet, stored failure-ID field or new Failed-cell enrichment.
Recorded requirement details remain available in existing execution and PR views.
The maintainer approved the main Verify Repository facet implementation and
its complete read ceilings on 2026-12-01.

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
Shared-source SQL is defined once in verify/README.md; related execution-detail
changes have their own approvals in execution.md.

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

### Agreed loading baseline

The maintainer approved independent row/chart/open-facet rendering, section-local
errors, one resolved selection, stale-response cancellation, list-only cursor
navigation and status/verdict open by default. Preserve those decisions. The
original subset cost `3 + O` Bifrost statements with eight facets and at most one
Card lookup; the agreed extension below explicitly records the complete new
ceiling rather than silently retaining the old eight-facet count.

## Requirement filtering: excluded by the maintainer

Individual-requirement discovery is unnecessary now. Keep the existing overall
`verdict = failed` filter and separate execution lifecycle status. The proposed
`failed_requirement_ids` stored field, writer/staging changes, array membership
filter, Failed facet, new list-cell batch and their extra budgets are removed.
No output-schema change, warehouse rebuild, migration or backfill is needed.
The original audit's requirement-discovery recommendation is superseded by this
explicit scope decision; it must not reappear as an omitted-outcome finding.
Existing execution details and PR P4 retain their recorded-requirement behavior.

## Agreed Repository facet for the main Verify UI

Status: **approved by the maintainer, 2026-12-01**. This extends main Verify
discovery; it does not change PR detail or Repository page queries.

### Input, source and filter

Use the existing execution source, selected-result calculation and current
viewer authority. The nullable scalar `repository` is defined once in the
[shared execution-source SQL](README.md#keep-the-shared-execution-calculation),
from `subject_name` only when `subject_kind` is Repository.

It identifies a Repository Card family across policy versions. It is not a
provider owner/name, a PR display label or a new stored column. An unrelated
Card kind with the same subject name does not match. No registry/GitHub lookup,
PR metadata join or output permission is needed to compute this field.

Add `repository` to the existing Verify scalar-filter/facet allowlist and reuse
the existing binder's equality, negation and NULL behavior. Selecting a value
compiles to `repository = $n` on the derived source; values remain bound. NULL
uses existing “not set” behavior for executions without a Repository subject.
Keep typed clauses ANDed, the read-only WHERE display and existing URL state.
The logical Repository selection is one chip, not a hidden pair of filters.
Apply it before list pagination and both charts/every open facet, including
the Repository facet itself. Existing PR filters independently use their
already-approved optional metadata source.

### Query, loading and pagination

Prefix the shared execution source once, with the derived column above:

```sql
SELECT repository AS value, count(*) AS n
FROM executions
WHERE TRUE /* all active compiled typed filters, no list cursor */
GROUP BY repository
ORDER BY n DESC, value
LIMIT 11;
```

Read 11/show 10, retain selected values from URL state even outside the top ten,
and use existing more-values presentation. Status/Verdict remain open by
default; Repository loads only when opened through existing FacetRail/ui-load.
Its error stays local. Filter/range changes reset the list cursor and refresh
rows, both charts and open facets; closed facets invalidate without a read.
Paging changes only the list. Preserve independent rendering, cancellation,
current session authorization and exact internal-link hover preloading.
Grouping/navigation retains existing semantics and computes no verdict.

### Complete agreed read ceiling

Nine facets are supported after this extension. For O open facets (0…9),
page data costs `3 + O` Bifrost statements: one list, two charts and one per
open facet. Default two-open-facet loading stays **5**; all nine open costs
**12**, replacing the previous all-eight-open ceiling of 11. All analytical
reads can start independently in one dependency wave. Retain at most one
bounded Card-label lookup separately; it can add a subsequent request wave.
A list continuation costs one statement; opening Repository adds one. There
are no new execution-output reads or per-row calls.

Initial HTML uses one browser request; changed-population client navigation
at most one data plus one support request; list continuation one data request;
facet expansion one existing ui-load request. Each analytical SELECT uses one
streamed query request. Verify has no free-form predicate-validation calls.
Capture existing shell/session/authority/control costs separately at their
owners rather than claiming zero PostgreSQL work from these data counts.

### Implementation owners and proof

Extend `schemas.ts::EXECUTIONS`/execution filter allowlists, the existing Binds
and facet owner, `verify-host.ts`, `server/support.ts` and Verify route/component
composition. Regenerate the UI catalog from source schemas when needed. Private
prop/factoring choices stay with implementation; no new backend endpoint,
lifecycle reducer, persisted schema or generic filter language is introduced.
CLOSE-001's approved work/worktrees are unaffected.

Reuse existing Verify/native/browser fixtures. Prove the same Repository name
across policy versions matches, another Card kind with that name does not,
combined filters affect rows/charts/counts before paging, and current authority
hides foreign/unreadable executions. Check lazy loading, cursor resets and local
facet failures. Capture the 5-default/12-all-open ceilings at 1/50 rows and use
native EXPLAIN/published/live evidence for the shared source. Source inspection
is not runtime proof; the composed extension remains native-unverified.

## SvelteKit navigation

Follow the [shared loading/preloading contract](../README.md#sveltekit-loading-and-hover-preloading).
Use internal links and existing authenticated route loads so hovering a specific
execution, PR or page link preloads that destination. Do not fetch all linked
rows eagerly. The approved Repository extension above sets the complete all-open facet
ceiling; all other loading and navigation decisions remain in force.
