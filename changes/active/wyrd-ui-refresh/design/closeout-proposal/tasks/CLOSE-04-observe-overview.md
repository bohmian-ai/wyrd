---
id: CLOSE-04
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-03]
---

# Overview panels over stamped root Services

## Outcome and scope

Overview: Requests/error-rate/p50/p95/Error logs stats; Requests/Error-rate/Latency trends; Services and descriptions; recent failures; Service/environment selectors; signal coverage; Save as dashboard and Open in Query.

This is a draft, not implementation authorization. D1, name_version/selected rejection and no span dedup are settled. No new population decision.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Overview: Requests/error-rate/p50/p95/Error logs stats; Requests/Error-rate/Latency trends; Services and descriptions; recent failures; Service/environment selectors; signal coverage; Save as dashboard and Open in Query.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### O1 — Overview root stats

```sql
SELECT count(*) AS requests, count(*) FILTER (WHERE status_code = 2) AS errors, 100.0 * count(*) FILTER (WHERE status_code = 2) / nullif(count(*),0) AS error_rate, percentile_cont(0.5) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) / 1e6 AS p50_ms, percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) / 1e6 AS p95_ms FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4);
```

### O2 — Requests

```sql
SELECT date_bin($5::interval,start_time_unix_nano) AS at, deployment_environment, count(*) AS requests FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY at,deployment_environment ORDER BY at,deployment_environment LIMIT 20001;
```

Every series remains separate. No browser tail folding. Above the explicit series/point ceiling refuse with a narrower-range/selection message; never truncate into a complete chart. All three charts use the same selected root population; range-level rate/p95 is O1, not a bucket average.

### O3 — Error rate

```sql
SELECT date_bin($5::interval,start_time_unix_nano) AS at, deployment_environment, 100.0 * count(*) FILTER (WHERE status_code = 2) / nullif(count(*),0) AS error_rate FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY at,deployment_environment ORDER BY at,deployment_environment LIMIT 20001;
```

Every series remains separate. No browser tail folding. Above the explicit series/point ceiling refuse with a narrower-range/selection message; never truncate into a complete chart. All three charts use the same selected root population; range-level rate/p95 is O1, not a bucket average.

### O4 — Latency

```sql
SELECT date_bin($5::interval,start_time_unix_nano) AS at, deployment_environment, percentile_cont(0.5) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) / 1e6 AS p50_ms, percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) / 1e6 AS p95_ms FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY at,deployment_environment ORDER BY at,deployment_environment LIMIT 20001;
```

Every series remains separate. No browser tail folding. Above the explicit series/point ceiling refuse with a narrower-range/selection message; never truncate into a complete chart. All three charts use the same selected root population; range-level rate/p95 is O1, not a bucket average.

### O5 — Services

```sql
SELECT service_name,service_version,deployment_environment,count(*) AS requests,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) / 1e6 AS p95_ms,max(start_time_unix_nano) AS latest FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY service_name,service_version,deployment_environment ORDER BY errors DESC,service_name,service_version,deployment_environment LIMIT 201;
```

Display 200, indicate continuation/limit honestly. Descriptions: one cards.lookup of exact valid Service refs from displayed rows, include_inbound false; omit an invalid observed version from that lookup only. No name_version. Continuation uses the complete sort tuple, not OFFSET.

### O6 — Error-log total

```sql
SELECT count(*) AS error_logs FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND severity_number >= 17 AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4);
```

### O7 — Recent root failures

```sql
SELECT encode(trace_id,'hex') AS trace_id,encode(span_id,'hex') AS span_id,name,service_name,service_version,deployment_environment,start_time_unix_nano,duration_nano,status_message FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) AND status_code = 2 ORDER BY start_time_unix_nano DESC,trace_id,span_id LIMIT 6;
```

### O8a — Selector service_name from bifrost.traces.spans

```sql
SELECT service_name FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND service_name IS NOT NULL AND ($3::text IS NULL OR service_name > $3) GROUP BY service_name ORDER BY service_name LIMIT 201;
```

Merge bounded already-unique labels for presentation only; More/search explicitly continues each source. A capped list never supplies a population count. Selector choices intentionally ignore the selected value so another value can be chosen.

### O8b — Selector service_name from bifrost.logs.records

```sql
SELECT service_name FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND service_name IS NOT NULL AND ($3::text IS NULL OR service_name > $3) GROUP BY service_name ORDER BY service_name LIMIT 201;
```

Merge bounded already-unique labels for presentation only; More/search explicitly continues each source. A capped list never supplies a population count. Selector choices intentionally ignore the selected value so another value can be chosen.

### O8c — Selector service_name from bifrost.metrics.points

```sql
SELECT service_name FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND service_name IS NOT NULL AND ($3::text IS NULL OR service_name > $3) GROUP BY service_name ORDER BY service_name LIMIT 201;
```

Merge bounded already-unique labels for presentation only; More/search explicitly continues each source. A capped list never supplies a population count. Selector choices intentionally ignore the selected value so another value can be chosen.

### O9a — Selector deployment_environment from bifrost.traces.spans

```sql
SELECT deployment_environment FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND deployment_environment IS NOT NULL AND ($3::text IS NULL OR deployment_environment > $3) GROUP BY deployment_environment ORDER BY deployment_environment LIMIT 201;
```

Merge bounded already-unique labels for presentation only; More/search explicitly continues each source. A capped list never supplies a population count. Selector choices intentionally ignore the selected value so another value can be chosen.

### O9b — Selector deployment_environment from bifrost.logs.records

```sql
SELECT deployment_environment FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND deployment_environment IS NOT NULL AND ($3::text IS NULL OR deployment_environment > $3) GROUP BY deployment_environment ORDER BY deployment_environment LIMIT 201;
```

Merge bounded already-unique labels for presentation only; More/search explicitly continues each source. A capped list never supplies a population count. Selector choices intentionally ignore the selected value so another value can be chosen.

### O9c — Selector deployment_environment from bifrost.metrics.points

```sql
SELECT deployment_environment FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND deployment_environment IS NOT NULL AND ($3::text IS NULL OR deployment_environment > $3) GROUP BY deployment_environment ORDER BY deployment_environment LIMIT 201;
```

Merge bounded already-unique labels for presentation only; More/search explicitly continues each source. A capped list never supplies a population count. Selector choices intentionally ignore the selected value so another value can be chosen.

### O10a — Coverage bifrost.traces.spans

```sql
SELECT service_name,service_version,deployment_environment,count(*) AS records,max(start_time_unix_nano) AS latest FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY service_name,service_version,deployment_environment ORDER BY service_name,service_version,deployment_environment LIMIT 201;
```

Coverage page is bounded and labeled. Joining already aggregated display identities is presentation only. Use a complete identity cursor for continuation.

### O10b — Coverage bifrost.logs.records

```sql
SELECT service_name,service_version,deployment_environment,count(*) AS records,max(time_unix_nano) AS latest FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY service_name,service_version,deployment_environment ORDER BY service_name,service_version,deployment_environment LIMIT 201;
```

Coverage page is bounded and labeled. Joining already aggregated display identities is presentation only. Use a complete identity cursor for continuation.

### O10c — Coverage bifrost.metrics.points

```sql
SELECT service_name,service_version,deployment_environment,count(*) AS records,max(time_unix_nano) AS latest FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY service_name,service_version,deployment_environment ORDER BY service_name,service_version,deployment_environment LIMIT 201;
```

Coverage page is bounded and labeled. Joining already aggregated display identities is presentation only. Use a complete identity cursor for continuation.

### O11 — Exact reporting-Service count

```sql
SELECT count(*) AS reporting_services FROM (SELECT service_name,service_version,deployment_environment FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) UNION SELECT service_name,service_version,deployment_environment FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) UNION SELECT service_name,service_version,deployment_environment FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4)) AS identities;
```

This UNION returns one homogeneous identity relation for a real distinct-count question. It has no source tags, NULL padding or multiplexed panels. Source refusal refuses this scalar, not other authorized panels.

### O12 — Metric-point total

```sql
SELECT count(*) AS points FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4);
```

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X01 | L/observe.ts:1247-1253 rootsOf; Binds.roots at :145 only for Overview; ROOT_P at :1257; Overview trace-membership join :1319-1329. | O1-O5, plain root predicates; CLOSE-04. Keep trace investigation membership logic outside Overview. |
| X02 | L/observe.ts:1287-1304 keyed/perService, selected CASE at :1300,1319,1321; :1313-1314 grouping sets; :1390-1443 flagged/pooled row splitting, choices/coverage derived from capped display rows. | O1-O12 independent sections; CLOSE-04. Delete only owner-local keyed, not unrelated keyed(result) utility. |
| X03 | Q/cards/field_resolver.rs:11-13,21,63-66 name_version docs/entry/mapping; :125 name_version_in_compiles_to_one_bound_array test. L/observe.ts:1210-1220 MAX_FILTER_BYTES/FILTER_FRAME and :1459-1485 greedy identity/filter paging callers. | Existing cards.lookup exact refs/UIDs, one bounded request; CLOSE-04. Keep card_uid filter and its tests. |
| X28b | H/ui-pages.test.ts:1159 supporting() recognizes grouping SQL. H/ui-pages.integration.test.ts:99 grouped detection. | Identify fixture reads by actual panel owner/ordinary result schema; hold a specific panel and prove unrelated panels render. CLOSE-04/05/08. Do not add a new fixture engine. |
| X28c | H/ui-pages.test.ts:2023-2035 exact [5,1], five-read count and name_version filter literal. | Correct root ownership under child-Service mismatch, 18B/one lookup fixed ceiling, exact descriptions, grant denial and selection WHERE; CLOSE-04. |
| X28h | H/ui-pages.test.ts:2617 isActivity grouping signature; :2638 held whole-range signature. H/ui-fixtures.ts:407 facetsFor grouping parser, :434 wholeFor parser, :451-452 dispatch and :920 Overview grouping detector. | Typed homogeneous fixtures for the actual panel SQL/result; retain held-response/independent scheduling assertions. CLOSE-04/05/08. |

Rewrite Overview ui-pages and ui-library integration cases using roots owned by different Services than their children, duplicate retries already fenced at storage, multiple environments and exact pooled latency. Saved chart reruns its exact per-panel statement.

## Named branch salvage

Port only the following commit/symbol hunks under delete-list.md, BRANCH SALVAGE. Its per-commit file/range list is the maximum candidate source; the narrower symbol restriction wins. All unlisted hunks are excluded, generated files are regenerated and old evidence is not proof.

Commit bf04f2c1d:

CLOSE-04: only removal of name_version identity batching and exact valid-ref cards.lookup enrichment. Use existing executor cards.lookup directly with refs and include_inbound false; the imported lookupCards helper does not exist in core. CardLookupRequest fields are verified in wyrd-spec/src/registry/lookup.rs:31-45. Never restore missing exports or packed Overview SQL.

- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts: +11, +17, +1214,0, +1406, +1459,4, +1464.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- 15aa522e8: discard merge result from delivery. Read individual source commits only; never replay this integration.
- 9aec7b437: discard merge result from delivery. Read individual source commits only; never replay this integration.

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
