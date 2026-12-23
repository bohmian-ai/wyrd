---
id: CLOSE-05
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-04]
---

# Plain Observe Traces, Spans and Logs

## Outcome and scope

Traces/Spans/Logs: stat scalars and sparklines, facet rail, paged record table, trace counts, waterfall, span/log drawer, subject filters, Query links and reloadable cursor/range selections.

This is a draft, not implementation authorization. P10 identity-only completeness exception; D1 is Overview-specific and does not remove legitimate trace-membership investigation.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Traces/Spans/Logs: stat scalars and sparklines, facet rail, paged record table, trace counts, waterfall, span/log drawer, subject filters, Query links and reloadable cursor/range selections.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### T1 — Trace list

```sql
SELECT start_time_unix_nano,name,service_name,service_version,deployment_environment,duration_nano,status_code,encode(trace_id,'hex') AS trace_id,encode(span_id,'hex') AS span_id FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) ORDER BY start_time_unix_nano DESC,trace_id,span_id LIMIT 51;
```

The existing trace investigation can match any span with an allowlisted filter: add trace_id IN (SELECT trace_id FROM bifrost.traces.spans WHERE the same range AND that filter). Keep this domain behavior for trace investigations; D1 governs Overview only. Cursor uses the full existing sort tuple.

### T2 — Span/log list

```sql
SELECT time_unix_nano,observed_time_unix_nano,wyrd_request_id,severity_number,severity_text,service_name,service_version,deployment_environment,body_text FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz ORDER BY time_unix_nano DESC,observed_time_unix_nano,wyrd_request_id LIMIT 51;
```

Spans use SELECT start_time_unix_nano,name,service_name,duration_nano,status_code,trace_id,span_id FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz ORDER BY start_time_unix_nano DESC,trace_id,span_id LIMIT 51. Preserve existing cursor tie columns; no SELECT from synthetic population.

### T3 — One facet

```sql
SELECT service_name,count(*) AS records FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz GROUP BY service_name ORDER BY records DESC,service_name LIMIT 11;
```

Instantiate once per selected allowed column and source, with its real partition time and the same selected filter population. Traces use count(DISTINCT trace_id) when faceting trace membership. A severity_text facet may also aggregate max(severity_number) as its display level: one homogeneous facet, not packing.

### T4 — One stat scalar

```sql
SELECT count(*) AS records,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz;
```

A stat panel can return several related measures in one scalar row. Apply its own root/filter restriction. Counts across sources remain separate statements.

### T5 — One stat timeline

```sql
SELECT date_bin($3::interval,start_time_unix_nano) AS at,count(*) AS records,count(*) FILTER (WHERE status_code = 2) AS errors FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz GROUP BY at ORDER BY at LIMIT 201;
```

### T6 — Counts for displayed traces

```sql
SELECT encode(trace_id,'hex') AS trace_id,count(*) AS spans,count(*) FILTER (WHERE status_code = 2) AS errors FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND trace_id IN (decode($3,'hex'),decode($4,'hex')) GROUP BY trace_id ORDER BY trace_id LIMIT 51;
```

Only displayed IDs. A trusted full-trace interval may widen beyond dashboard range; an originating root duration does not prove every child is inside that interval. If no trusted lifetime exists, apply P10 full-identity semantics and label counts accordingly. Do not retain the arbitrary one-hour slack as proof of completeness.

### T7 — Full waterfall

```sql
SELECT encode(span_id,'hex') AS span_id,encode(parent_span_id,'hex') AS parent_span_id,name,service_name,start_time_unix_nano,duration_nano,status_code FROM bifrost.traces.spans WHERE trace_id = decode($1,'hex') ORDER BY start_time_unix_nano,span_id LIMIT 10001;
```

Use existing TRACE_SPANS value if different: SQL is ceiling+1, server/loader detects excess and refuses complete-waterfall rendering. No silent partial trace. Retain existing byte/deadline ceilings. Time-partition pruning is P10 exception when lifetime is unknown; EXPLAIN still checks trace Bloom/file pruning. No epoch window.

### T8 — Exact span

```sql
SELECT * FROM bifrost.traces.spans WHERE trace_id = decode($1,'hex') AND span_id = decode($2,'hex') LIMIT 2;
```

One expected identity, two detects an impossible duplicate without adding UI dedup. Use exact trusted start_time when supplied; otherwise P10. Log detail keeps its exact time and tuple tie predicates, LIMIT 2. Do not infer time from UUIDs.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X13 | L/observe.ts:236-286 statQueries synthetic populations, s-index/m-index columns, wholeRows splitting; :316-369 facetsQuery grouping/typed f-index/rank/ facetValues; :1098-1120 packed trace summary representation. | T3-T5 literal per-panel SQL; CLOSE-05. Delete duplicate portable-vs-packed SQL family, keep exact executed SQL/binds for each actual panel. |
| X14 | L/plot.ts:43-75 timeSeries sum/rank/tail fold and sorting; :103 redundant point sorting in recordedSeries. | Existing typed grouping loop :90-100 without value changes, ordered server rows; CLOSE-05. Preserve legitimate chart-specific other in E3. |
| X19 | L/observe.ts:1860-1865 waterfall no-ceiling SQL; :1879-1891 span detail no-ceiling SQL. | T7/T8 ceiling+1 and explicit P10 exception; CLOSE-05. Keep full-trace navigation semantics. |
| X28b | H/ui-pages.test.ts:1159 supporting() recognizes grouping SQL. H/ui-pages.integration.test.ts:99 grouped detection. | Identify fixture reads by actual panel owner/ordinary result schema; hold a specific panel and prove unrelated panels render. CLOSE-04/05/08. Do not add a new fixture engine. |
| X28d | H/ui-library.test.ts:271 grouping-facet SQL fixture, :308 GROUPING SETS expectation; :1546-1557 scalar/timeline packing literals. | Unequal groups and correct scalar/timeline/facet outputs; parameterization and fixed ceiling at two sizes; CLOSE-05. |
| X28e | H/ui-library.test.ts:1504-1516 whole trace SQL string equality. | Preserve the behavior: child-matching trace is found, displayed trace IDs are counted in one batch, full-trace counts not limited to guessed clock slack. Delete exact SQL spelling only. CLOSE-05. |
| X28h | H/ui-pages.test.ts:2617 isActivity grouping signature; :2638 held whole-range signature. H/ui-fixtures.ts:407 facetsFor grouping parser, :434 wholeFor parser, :451-452 dispatch and :920 Overview grouping detector. | Typed homogeneous fixtures for the actual panel SQL/result; retain held-response/independent scheduling assertions. CLOSE-04/05/08. |

Rewrite ui-library and ui-pages Observe SQL string pins as filtering/population/denial/cursor tests, preserving the child-match trace behavior. Renderer keeps source values and gaps unchanged.

Delete generic folding/ranking assertions at H/ui-library.test.ts:351-386; replace them with source-point preservation, typed captions and gaps. An authored series named other remains its own series.

## Named branch salvage

None. In particular, no TASK-001 branch hunk enters core. The previous task may already supply shared kept behavior.

## Ordered acceptance and execution evidence

Implement cohesive behavior, then record actual focused commands/results and candidate identity here. Do not manufacture RED from environment or build failures. Use existing runners and StatementCapture. Scenarios define coverage, not a forced order or a new framework.

1. Open every named panel through its real HTTP/UI consumer and compare content, order, labels, links and interactions with the reference. Empty, loading, denied, unavailable and failed sources remain distinct. No count derived from a capped display list is labeled complete.
2. At 1 and 50 displayed rows (and the existing larger retained fixtures where applicable), assert the fixed data-statement budget in findings-disposition.md, Budget ledger. Capture total HTTP, PostgreSQL data/control/permission statements, Bifrost statements and dependent waves including shared layouts. No per-row reads; opening a continuation issues only that page, never page-one-through-N replay.
3. Seed multi-day Bifrost published plus live data and run EXPLAIN/EXPLAIN ANALYZE for each changed read shape. Show real time-partition and stamped-dimension/identity file pruning. Identity-only P10 reads explicitly demonstrate Bloom/file pruning and explain why time pruning is unavailable; do not invent timestamp windows. Do not require absence of a Bifrost sort.
4. For each changed PostgreSQL read, EXPLAIN at the large fixture proves the intended existing/proposed identity, latest, primary, listing or binding index. No per-row correlated lookup/count subplans. Mark a storage type N/A only when no read of that storage changes; counts over a matching range are distinguished from scanning unrelated rows.
5. Run as both a user and service account with scoped grants. Authorized panels expose only allowed tenant/parent/source rows. Without the needed grant the panel refuses and exposes no counts/identities from that source. A mixed-source derived query must authorize every source; independent authorized panels remain usable.
6. Re-run Open in Query on the exact producing SQL/binds and compare the displayed dataset. Browser only formats/layouts rows, never changes their measured population or mathematical values.

## Verification and handoff

Future execution only; none is claimed in this draft. Discover the owning mise task/selector before running the focused test. UI source changes require mise run ui:check; schema/generated contract changes also require mise run codegen:check. Use the narrow relevant Rust/PostgreSQL/Bifrost lane during implementation, not gate per scenario. No benchmark, new harness, ignored/weakened test or synthetic host load. Full aggregate and journey evidence is collected once in CLOSE-16.

Return implemented with exact behavior/verification evidence and limitations. Maintainer initiates review. Findings first compare the mock and plainness, name the user-visible defect or growing budget, and state the plain fix. After two FIX_REQUIRED rounds stop and escalate; do not automatically generate a third remediation or alter approved design.
