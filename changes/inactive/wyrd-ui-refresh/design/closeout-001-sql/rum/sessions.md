# Browser RUM: Sessions

Route: /t/:tenant/rum?tab=sessions, with app/range and selected session in URL.
Status: list, timeline, SQL, state and read budgets agreed.
Implementation/authority updates/runtime verification pending.
Read the [shared contract](README.md) for inputs, surfaces and validation.

## User journey

Inspect sessions with activity received in the selected application/time range,
then open one timeline and follow exact errors/backend traces. Keep a session
summary table and selected drawer. Use 50-row opaque cursor pages, not the current
capped unpaged list or silent 10,000-event timeline cutoff.

Summary times/counts describe selected-range activity. Label first/last seen and
observed duration honestly; don't assert whole session lifetime. Latest-event
release/environment replace string MAX. Keep recorded sampling context without
claiming paged rows describe all application traffic. No per-row payloads,
source maps, Card labels or Session Replay.

## Session summary query

```sql
SELECT session_id,
       min(client_time) AS first_seen,
       max(client_time) AS last_seen,
       last_value(release ORDER BY client_time, sequence) AS release,
       last_value(environment ORDER BY client_time, sequence) AS environment,
       count(*) FILTER (WHERE kind = 'view') AS views,
       count(*) FILTER (WHERE kind = 'error') AS errors,
       count(*) AS events,
       min(sample_rate) AS sample_rate
FROM bifrost.rum.events
WHERE ingested_at >= $1::timestamptz
  AND ingested_at < $2::timestamptz
  AND application_id = $3
GROUP BY session_id
ORDER BY last_seen DESC, session_id ASC
LIMIT 51;
```

$1/$2 frozen ingestion window, $3 authorized application ID string. Group all
selected events per session; first/last seen are client event times. Sampling
rate retains the current recorded min field. Sort last_seen DESC/session ID ASC.
Read 51/show 50; next_cursor only when lookahead exists, based on row 50 not 51.
One Bifrost statement. Selected app/range/grouping work is still real scan/sort
work; LIMIT is not early-stop proof. Use the existing RUM server SQL owner.

## Exact page membership and list continuation

Slow pages passes exact stored normalized view name. Add after GROUP BY:

```sql
HAVING count(*) FILTER (WHERE kind = 'view' AND name = $4) > 0
```

This filters matching session groups, not their raw events. Counts/times/latest
metadata still include ALL in-range events of a matching session. No identity
subquery, page-only event WHERE clause, normalization/fingerprint or per-row read.
Unfiltered continuation (timestamp $4/session ID $5):

```sql
HAVING max(client_time) < $4::timestamptz
    OR (max(client_time) = $4::timestamptz AND session_id > $5)
```

Filtered continuation (page $4, cursor timestamp $5/session ID $6):

```sql
HAVING count(*) FILTER (WHERE kind = 'view' AND name = $4) > 0
   AND (max(client_time) < $5::timestamptz
        OR (max(client_time) = $5::timestamptz AND session_id > $6))
```

First page omits cursor; unfiltered list omits page membership. Keep approved
ORDER BY/LIMIT. All parameters are bound. Opaque cursor validation follows existing
Rust patterns and fixed app/window/order/filter context; cursor grants no authority.
No null-guard OR clauses, OFFSET, browser aggregation or new generic framework.

## Selected timeline

Show all selected-session event kinds within the SAME app/ingestion window;
label Events in selected range. Page membership narrows the list only, not the
opened timeline. Keep views/navigation, resource method/URL/status/duration,
errors, named actions, long tasks and vital values. Consistent client timestamps
avoid offsets restarting at zero for each page. No implicit lifetime expansion.

```sql
SELECT event, release, environment, sample_rate, ingested_at,
       sequence, client_time, event_id
FROM bifrost.rum.events
WHERE ingested_at >= $1::timestamptz
  AND ingested_at < $2::timestamptz
  AND application_id = $3
  AND session_id = $4
ORDER BY sequence ASC, client_time ASC, event_id ASC
LIMIT 51;
```

$1/$2 frozen range, $3 app string, $4 selected session string. Use existing
stored-event decoder/content permissions. Flat sequence/client_time/event_id
support cursor construction; public event already contains them, so no new
redundant UI columns or lookup. Subsequent page adds before ORDER BY:

```sql
AND (
  sequence > $5
  OR (sequence = $5 AND client_time > $6::timestamptz)
  OR (sequence = $5 AND client_time = $6::timestamptz AND event_id > $7)
)
```

$5/$6/$7 are last displayed sequence/client_time/event ID. Strict ascending
lexicographic advancement matches order. Read 51/show 50 with next_cursor; no
count query or 10,000-event silent truncation. One Bifrost statement per page.
Root/session authorization and empty/not-found behavior remain explicit.

Error selection opens existing exact error detail/mapping; correlated resources
open existing Observe by exact trace ID and resolved time. Those destinations
own their extra reads/permissions. Don't preload every mapping/trace or filter
selected timeline to the page that admitted the session into the list.

## HTTP/UI state and loading

Existing RUM explorer/standalone HTTP owners, TypeScript BFF adapter only:

| State | Meaning |
|---|---|
| page | Exact normalized view-name membership |
| cursor | Session-list continuation |
| session | Selected session ID |
| event_cursor | Timeline continuation |
| app/from/to | Common authorized application/frozen absolute window |

UI URL state round-trips reload/Back/share. App/range/page change clears both
cursors and old drawer; selecting another session clears event_cursor. Cursors
apply only to their own sections. Shared generic limit removal is approved;
fixed 50-event/session pages and the application selector's separate paging
are the contracts. A cursor cannot substitute another session/app/range.

| Interaction | Bifrost ceiling |
|---|---:|
| Initial list or list continuation/filter change | 1 |
| Open/page selected timeline, reuse list | 1 additional |
| Direct URL with list and timeline | 2 |
| Close drawer, reuse loaded list | 0 |

One existing explorer request per requested interaction; load only changed
sections. Direct list+timeline reads share existing app/catalog lookup and can
run independently afterwards. Capture metadata/auth/audit SQL at its owner.
Selector first page only when requested, selector continuation separate.
Timeline failure preserves the list; missing/denied app gates both. Empty list
is [], absent selected in-range session is existing explicit not-found.

No Performance reads, hidden count, per-row content or default polling. Existing
SvelteKit cancellation/stale-result invalidation/hover reuse apply as described
in README. Intentional exact destination preload has its normal read budget.

## Verification and source evidence

Existing HTTP/UI/native query and StatementCapture/plan machinery covers >50
sessions/events, tied cursor keys, page match with non-page/error events retained,
range/app isolation, latest rather than lexical metadata, truthful observed time,
selected timeline event-kind coverage, missing/denied root, section errors and
no per-event followups. Compare two source sizes (e.g. 1/50) for fixed budgets;
shared cursor/decoder/bucket dependencies are tested once at their owner.
Actual partition/Bloom/group/sort plans are implementation evidence, not LIMIT
claims, SQL-text tests or a new benchmark/harness.

Inspected: components/rum/sql.rs sessions/timeline; service.rs sessions_of;
wyrd-spec/rum.rs session/explorer DTOs; UI rum/(explorer)/+page.svelte, rum-host.ts
and server/rum-explorer.ts under crates/wyrd/wyrd-server/wyrd-ui.
Production code/browser integration remain pending; native runtime proof is linked below.

## Runtime evidence

[Runtime SQL proof](../../closeout-001-runtime-sql-proof.md) records successful
actual RUM queries, 53 result/cursor checks, native plans and the retained PG
mapper plan test. Published-file skipping, integrated page/HTTP statement counts
and UI behavior remain implementation verification; do not claim this isolated
query proof completes them.
