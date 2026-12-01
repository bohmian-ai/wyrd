# Cards overview

Route: /t/:tenant/cards
Status: page read contract agreed; implementation and verification pending.
No production changes or new runtime/EXPLAIN proof in this inspection.

## Page and data

The user browses registered Card versions, filters them, pages the results and
opens an exact version. It is not a latest-version-per-family catalog.

| View | Source | Reads |
|---|---|---|
| Card rows: kind, name, version, status, UID, updated time | cards.list → PostgreSQL wyrd.cards | One bounded page |
| Kind rail | Static CARD_KINDS | None |
| Lifecycle selector | Static CARD_STATUSES | None |
| Prerelease toggle | A filter on cards.list | No separate read |
| Search/filter field | Existing metadata-query compiler | Part of the same list read |
| Footer | Returned page length and next_cursor | No COUNT query |
| Open Card | Exact kind/name/version/UID from its row | Destination detail load only |

There are no charts, dynamic facet counts, inventory totals or Bifrost queries
on this page. cards.inventory is a different endpoint used elsewhere; adding it
here would not serve the existing page.

## Existing request and owners

```ts
cards.list({
  limit: 50,
  cursor: input.cursor ?? null,
  // Include only selected filters:
  kind, status, include_prerelease, filter
})
```

Source chain:

- Host: src/routes/t/[tenantKey]/cards/+page.server.ts and +page.svelte.
- URL state: src/lib/cards-host.ts::readInventory / writeInventory.
- Loader: packages/ui/src/lib/cards.ts::loadCardInventory / inventoryFilter.
- Rendering: packages/ui/src/lib/components/CardInventory.svelte.
- Server: components/cards/service.rs::list_cards / summary_from_row.
- SQL: wyrd-sql/src/queries/cards/list.rs::query_cards, push_card_filters,
  push_keyset_cursor; row_types/cards.rs::CARD_ROW_COLUMNS.

Paths under src/ and packages/ above are relative to
crates/wyrd/wyrd-server/wyrd-ui. Server paths are relative to
crates/wyrd/wyrd-server/src. SQL paths are relative to crates/wyrd/.

## Current SQL

Unfiltered first page (default excludes deleted and prerelease versions):

```sql
SELECT card_uid, data_tenant_id, kind, name, version,
       spec, spec_hash, artifact_hash, labels, annotations,
       status, sub_principal_id, act_principal_id,
       created_at, updated_at, card_blob_uri
FROM wyrd.cards
WHERE status <> 'deleted'
  AND NOT version_is_prerelease
ORDER BY created_at ASC, card_uid ASC
LIMIT 51;
```

The existing owner adds only the selected predicates using bound values:
kind/name/status/version bounds, compiled metadata filter, readable Card scopes
and the cursor. Tenant isolation is already enforced by TenantConn/RLS; never
replace it with browser-supplied tenant SQL or drop readable-version scopes.
The server returns empty for an explicit deleted-status request without reading
Card rows. Existing versions and lifecycle behavior are preserved.

The server currently materializes full CardRow values and then projects them
into CardSummary. The page needs only summary metadata. The full spec, labels,
annotations, principals and blob URI are not required in the returned rows.
Metadata filters may still refer to labels/annotations in WHERE without selecting
them. Service descriptions must remain present in the API summary as required
by architecture/wyrd-design.md; the overview itself does not display them.

## Agreed list SQL: summary projection, same semantics

Approved by the maintainer ("Agree"): retain one row per registered version,
existing filters/readable scopes, registration order and standard 50-row cursor
pages, while projecting only the existing CardSummary fields. Preserve the
Service string-description contract. No new endpoint or UI query owner.

```sql
SELECT card_uid, kind, name, version, spec_hash, artifact_hash,
       CASE WHEN kind = 'Service'
                  AND jsonb_typeof(spec -> 'description') = 'string'
            THEN spec ->> 'description' END AS description,
       status, created_at, updated_at
FROM wyrd.cards
WHERE status <> 'deleted'
  AND NOT version_is_prerelease
ORDER BY created_at ASC, card_uid ASC
LIMIT 51;
```

The CASE preserves the existing string-only Service description contract; it
is not general spec hydration. Use one internal summary row projection at the
existing list owner, preserving wire CardSummary and all current filters.
Do not change full-Card inspection, duplicate the list owner, add a new API,
or widen this change into inventory/lookup endpoints merely because they also
map CardRow values. query_cards has one current production caller: list_cards.

Keep the same cursor tail for the next page:

```sql
AND (created_at, card_uid) > ($1::timestamptz, $2::uuid)
```

Place it before ORDER BY and bind positions through the existing QueryBuilder.
The snippet's $1/$2 name the cursor values only; additional active filters can
shift positions. Reuse the opaque next_cursor codec. Read 51/show 50, advancing
from the last displayed row. Preserve the existing oldest-first registration
order, browser Back behavior, and reset the cursor on any filter change.
No OFFSET, growing prefixes or fetch-all-then-filter.

## Search and filters

Approved by the maintainer ("Agree"): keep the existing UI search/filter
behavior and compiler/binding, without an additional read or search system:

- Kind/status/prerelease changes are predicates in this one list query; the
  static controls require no facets query.
- A single plain search word becomes an escaped case-insensitive literal name
  regex through inventoryFilter. Example support becomes name =~ "(?i)support",
  compiled into a bound PostgreSQL regex predicate.
- Other expressions use the existing metadata-query grammar and compiler;
  invalid expressions remain errors, not a second search attempt.
- Labels/annotations and readable-version scope predicates remain server-owned.
  Do not interpolate free-form input into SQL or silently remove any predicate.

A substring/regex filter can scan candidates even with LIMIT 51. No matching
name-search index was identified in the reviewed migrations. Do not claim that
keyset pagination or the current labels GIN guarantees a selective text plan.
No new search language, trigram dependency or search service is proposed here.

## Agreed ordered indexes

Approved by the maintainer ("Agree"): add the two indexes below through an
additive migration and verify both all-kind and selected-kind cursor paths with
tenant-scoped EXPLAIN using existing Postgres tests. Preserve existing query
order and filters. The extra index write/storage cost is accepted; arbitrary
regex/metadata predicates are not promised index-only or bounded scanning.

The reviewed migrations do not define an index matching the registration-order
cursor. Existing kind/status and latest-version indexes serve other orders.
Use an additive migration, not edits to historical migrations:

```sql
CREATE INDEX cards_registration_page
ON wyrd.cards (data_tenant_id, created_at, card_uid)
WHERE status <> 'deleted';

CREATE INDEX cards_kind_registration_page
ON wyrd.cards (data_tenant_id, kind, created_at, card_uid)
WHERE status <> 'deleted';
```

The first serves All kinds; the second serves a selected kind without sorting
that kind's history. Keep RLS and existing filters. Indexes add write/storage
cost; no covering spec/JSON payload or index per filter combination is proposed.
Verify these exact shapes against real tenant-scoped EXPLAIN before concluding
that they satisfy the plan. Status/regex filters can reject candidates; this
is not a claim that every arbitrary metadata query avoids all scanning.

## SvelteKit navigation and budget

Use the [shared loading/preloading contract](../README.md#sveltekit-loading-and-hover-preloading).
The route already loads through an authenticated +page.server.ts. Card rows and
Next page currently emit button actions handled by goto; they do not inherit
the body's hover preloading. Use real internal links through the existing host
boundary, retaining the exact Card ref and filters/cursor. Copy UID stays a
button. Do not fetch Card definitions for all rows on page render.

Per inventory page/filter/cursor load: one cards.list operation, no Bifrost,
no Card detail/label hydration and one page-data wave. The current SQL owner
issues SET LOCAL statement_timeout and one page SELECT; transaction setup,
authorization/auditing and commit remain existing owner behavior and must not
be misreported as a two-statement whole-endpoint budget. Hovering one detail
link costs that destination's bounded read contract, separately from this page.

## Verification and decisions

Use existing CardInventory UI/SDK integration tests and the SQL owner's real
Postgres tests: preserve wire summaries including Service descriptions, filters,
permissions, cursor ties and empty/error behavior. StatementCapture at 1 and
50 rows must show no per-row reads. Use EXPLAIN on a large seeded tenant for
All kinds and one-kind registration pages and representative existing filters.
Verify hover navigation in the existing browser test owner. No benchmark or
new test harness is proposed.

All presented overview decisions are agreed: summary projection, existing
list/filter/cursor semantics, both ordered indexes and retained search behavior.
Implementation and runtime/EXPLAIN verification remain pending.

The shared SvelteKit hover policy is already agreed; applying it here does not
require inventing a new prefetch mechanism.
