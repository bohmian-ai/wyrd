# Browser RUM: Errors

Route: /t/:tenant/rum?tab=errors, app/range and selected group/error in URL.
Status: grouping, occurrences, exact detail, mapper, SQL/state/budgets agreed.
Implementation/authority updates/runtime verification pending.
Use the [shared RUM contract](README.md); HTTP/Rust server and TypeScript UI own reads.

## User journey and presentation

Inspect error type/message groups, open paged occurrences, then select exact
error/stack detail and its session. Keep exact stored type+message grouping;
no new fingerprint/normalization engine or charts. Occurrence counts are observed
samples; affected-session counts are approximate and visibly ~N. No extrapolated
traffic. Original stack, mapped/unmatched/unavailable/no-stack status and existing
source permission remain at the selected-error owner.

## Error group list

```sql
SELECT error_type, message,
       count(*) AS occurrences,
       approx_distinct(session_id) AS sessions_estimate,
       max(ingested_at) AS last_seen
FROM bifrost.rum.events
WHERE ingested_at >= $1::timestamptz
  AND ingested_at < $2::timestamptz
  AND application_id = $3
  AND kind = 'error'
GROUP BY error_type, message
ORDER BY occurrences DESC, last_seen DESC, error_type ASC, message ASC
LIMIT 51;
```

$1/$2 selected ingestion window, $3 authorized app ID string. Exact group pair
is its identity, not MAX(event_id) or an invented group table. No scalar latest
occurrence is needed because clicking opens the group occurrences. Remove the
old latest_event_id result/UI assumption and exact DISTINCT session count.
Read 51/show 50; no total-count query. One plain Bifrost aggregate statement.

Continuation adds after GROUP BY, before approved ORDER BY/LIMIT:

```sql
HAVING count(*) < $4
    OR (count(*) = $4 AND max(ingested_at) < $5::timestamptz)
    OR (count(*) = $4 AND max(ingested_at) = $5::timestamptz
        AND error_type > $6)
    OR (count(*) = $4 AND max(ingested_at) = $5::timestamptz
        AND error_type = $6 AND message > $7)
```

$4/$5/$6/$7 are last DISPLAYED occurrence count/last_seen/type/message. Four
branches match mixed DESC/DESC/ASC/ASC order exactly. Approximate sessions are
not sort/cursor keys. Bind all values, keep frozen app/range/order context, no
OFFSET/new transformed key/per-group representative-event lookup. Next cursor
comes from row 50 only when row 51 exists. Validate through existing Rust patterns.

## Selected-group occurrences

```sql
SELECT event_id, ingested_at, client_time,
       session_id, view_id, release, environment
FROM bifrost.rum.events
WHERE ingested_at >= $1::timestamptz
  AND ingested_at < $2::timestamptz
  AND application_id = $3
  AND kind = 'error'
  AND error_type = $4
  AND message = $5
ORDER BY ingested_at DESC, event_id ASC
LIMIT 51;
```

$1/$2/$3 same frozen app/range; $4/$5 exact stored group type/message, no re-trim/
normalization. All matching error events in that scope qualify. Flat context
supports received/client timestamp, session, view and release/environment display.
No payload/stack/mapping/source object or per-row detail read. Continuation:

```sql
AND (ingested_at < $6::timestamptz
     OR (ingested_at = $6::timestamptz AND event_id > $7))
```

$6/$7 last displayed received time/event ID. Read 51/show 50, one statement;
strict received DESC/event ID ASC order matches latest seen. It doesn't infer
receipt order from UUID generation time. Empty group occurrences is an empty
page, query failure is explicit. Exact session links preserve app/range.

## Selected error event

```sql
SELECT event, release, environment, sample_rate, ingested_at
FROM bifrost.rum.events
WHERE ingested_at >= $1::timestamptz
  AND ingested_at < $2::timestamptz
  AND application_id = $3
  AND kind = 'error'
  AND event_id = $4
LIMIT 1;
```

$1/$2/$3 same frozen app/range; $4 exact selected event ID string. One Bifrost
statement, existing stored-event decoder and HTTP error-detail owner. No count,
latest-event guess, group identity lookup or event get per list row. Direct error
links from Sessions need not first load a group/occurrence page. Missing exact
in-range event is existing not-found; missing/denied app gates all reads.

Display type/message, client timestamp, release/environment, original minified
stack and session navigation. Existing source-map enrichment below runs only
here. Original frames require rum_source:read; source status/minified-stack
behavior remains with the owner. Source-map failure follows current owner behavior,
not a new client resolver. No external frame-URL fetch.

## Retained source-map metadata owner/query

```sql
SELECT p.path AS minified_path, NULL::uuid AS debug_id,
       a.artifact_id, a.deleted_at IS NOT NULL AS deleted
FROM unnest($3::text[]) AS p(path)
CROSS JOIN LATERAL (
  SELECT artifact_id, deleted_at
  FROM wyrd.rum_source_artifacts
  WHERE application_id = $1
    AND release = $2
    AND minified_path = p.path
  ORDER BY uploaded_at DESC, artifact_id DESC
  LIMIT 1
) a
UNION ALL
SELECT NULL::text, d.id, a.artifact_id,
       a.deleted_at IS NOT NULL
FROM unnest($4::uuid[]) AS d(id)
CROSS JOIN LATERAL (
  SELECT artifact_id, deleted_at
  FROM wyrd.rum_source_artifacts
  WHERE application_id = $1
    AND debug_id = d.id
  ORDER BY uploaded_at DESC, artifact_id DESC
  LIMIT 1
) a;
```

Postgres inputs: $1 server-resolved app UUID; $2 SELECTED error's recorded release;
$3 distinct parsed minified paths; $4 distinct build debug IDs. Use TenantConn/
RLS with no manual tenant predicate. Preserve current SQL owner
rum_source_artifacts_current/CURRENT_ARTIFACTS_SQL and its indexed path/debug
history lookups. UNNEST/LATERAL LIMIT1 earns its place: newest map OR tombstone
per requested identity without hydrating history. UNION ALL combines those
identity namespaces, not unrelated dashboard panels. Existing debug-ID precedence/
path fallback is retained; don't resurrect older live artifacts over tombstones.

One batched PG data statement for the selected stack, skipped without frames.
Existing map_work/resolve_maps fetch each distinct required live map once and
share its decoding across frames. Object I/O varies by unique maps; it is not
one per error or per frame. Keep existing 16 KiB reported stack, 32 MiB/map,
two process-wide read/decode permits and off-worker CPU work. No new cap/cache/
gate is introduced. Missing/late/tombstoned/expired maps preserve existing
unmatched/resolved/unavailable semantics and source-frame authorization.

## HTTP/UI state and interactions

Existing RUM explorer/standalone exact-error HTTP owners and TypeScript adapter:

| State | Meaning |
|---|---|
| cursor | Group-list continuation in Errors context |
| error_type + message | Both present or absent, exact selected group |
| occurrence_cursor | Independent selected-group continuation |
| error | Exact selected error event, with or without group |
| app/from/to | Common authorized app/frozen absolute range |

Half-specified group pair is typed invalid input. Bind strings, no client SQL.
Changing app/range clears group/error/cursors; changing group clears occurrence
cursor and old error. Tab changes clear unrelated filters/cursors. Retain existing
error-vs-session selection precedence; don't open hidden sibling timelines.
Shared generic limit removal is approved: lists use fixed cursor pages.

| Interaction | Bifrost ceiling | Source metadata |
|---|---:|---:|
| Group list/page | 1 | 0 |
| Open/page group occurrences, reuse parent | 1 additional | 0 |
| Select exact error from group or Sessions | 1 additional | <=1 batched PG map lookup |
| Direct Errors URL: groups + occurrences + error | 3 | <=1 batched PG map lookup |
| Close detail/group, reuse parent | 0 | 0 |

One existing explorer HTTP request loads requested/changed sections. A full
URL shares existing app/catalog metadata; all requested event queries can start
independently since group keys/error ID are supplied. Mapping follows selected
event data. Capture existing root/auth/audit/catalog SQL separately. Successful
parents/siblings survive section failures. Empty lists are [], exact missing event
not-found, root denial gates all. No Performance/hidden Sessions reads, eager
mappings, per-row RPC, count query or polling. Intentional hover/navigation to an
exact destination has its own budget; existing cancellation/preload reuse apply.

## Verification and inspected evidence

Reuse existing HTTP/UI/native query, StatementCapture and SQL owner EXPLAIN
machinery: two source sizes, group ties at all keys, strict occurrence cursor,
frozen scope, ~estimate labeling, no representative-ID guess and no per-row reads.
Mapper owner covers newest path/debug indexes, one batch at 1/50 identities,
tombstones/path fallback, repeated frames sharing unique-map fetch, late upload,
expired objects and source permissions. Do not duplicate those guarantees in UI
callers or assert SQL text. LIMIT doesn't prove aggregate/group/index pruning.
No new SDK read journey, benchmark/harness or production code. Native runtime proof is linked below.

Sources: components/rum/sql.rs error_groups/error; service.rs error_groups_of/
error_detail_of/resolve/map_work/resolve_maps; source_map.rs permits;
wyrd-sql/queries/rum.rs metadata statement/tests; wyrd-spec/rum.rs contracts;
UI rum/(explorer)/+page.svelte error table/drawer under
crates/wyrd/wyrd-server/wyrd-ui. Existing mapped stack behavior is retained.

## Runtime evidence

[Runtime SQL proof](../../closeout-001-runtime-sql-proof.md) records successful
actual RUM queries, 53 result/cursor checks, native plans and the retained PG
mapper plan test. Published-file skipping, integrated page/HTTP statement counts
and UI behavior remain implementation verification; do not claim this isolated
query proof completes them.
