---
id: CLOSE-2
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-1]
---

# Observe and verification pages

## Outcome and mock panels

Open Overview and see one root population in requests/errors/latency, Service table, signal coverage and failures. Continue to Traces/Logs/Metrics and preserve the selected range/dimensions. Open Verify and see the mock's lifecycle, Failed/Repository/PR facets, verdict and Verifier charts, sessions and PR generations. References: design/mock/src/observe/Overview.svelte; changes/active/verification-workflow-ui/design/mock/src/Verify.svelte, ExecPage.svelte and PullRequest.svelte. No standalone Metrics mock was found; preserve its approved conventions and explicitly approved metric limitation.

Own packages/ui/src/lib/observe.ts, schemas.ts, execution.ts, plot.ts, Observe/Verify/repository-pull routes and their host adapters. Consume storage/server work from CLOSE-1. No registry or settings redesign.

## Ownership and connected flow

One implementer works sequentially in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh. You are not alone in the codebase: preserve others' edits and adapt to them. No branch merge, checkout, reset, stash, worktree cleanup, commit or push is authorized. Write behavior fresh using named branch references in delete-list.md; do not transplant source files. The maintainer initiates review and the next task.

Viewer → existing HTTP owner → authorized Bifrost or TenantConn read → typed panel rows → rendering. Apply current viewer grants and parent masking before IO/aggregation, for both user and service account. Refuse a source without its grant; never substitute SYSTEM. Lists return 50 plus one for continuation unless another explicit bound is named. SQL values are binds. Preserve cancellation, byte limits and deadlines. UI paths below are relative to crates/wyrd/wyrd-server/wyrd-ui. All core citations are change/wyrd-ui-refresh at bce7e1c5a; other branch evidence is identified in delete-list.md.

## SQL conventions and evidence

Each statement below is a complete initial-page query. Add existing validated selection predicates before GROUP BY/LIMIT and the full ORDER BY tuple cursor for continuation; never interpolate a value. All telemetry panel variants carry service_name, service_version, deployment_environment, workload_card_uid and subject_card_uid predicates when selected. The metric statements spell them out. Selector choices omit only their own selected dimension. Overview uses root stamps, never child trace membership. Other trace investigations retain their existing any-matching-span behavior. References: tables/traces/spans.rs:76; tables/metrics/points.rs:112; packages/ui/src/lib/observe.ts:316,1268.

Bifrost names/time/error and PostgreSQL corrections are in findings.md. Typed membership array_has is verified in pinned functions-nested/src/array_has.rs:72; it is used only for verification filters, never metric arithmetic. Oracle uses the repository-pinned default functions; percentile_cont is exact and approx_percentile_cont is available for explicitly approximate sampled distributions. No histogram bucket is treated as a numeric sample. Plain SQL means independent panel populations, not deletion of necessary lifecycle/checkpoint joins.

## Overview panels

### Overview root stats
```sql
SELECT count(*) AS requests, count(*) FILTER (WHERE status_code = 2) AS errors, 100.0 * count(*) FILTER (WHERE status_code = 2) / nullif(count(*),0) AS error_rate, percentile_cont(0.5) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) / 1e6 AS p50_ms, percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) / 1e6 AS p95_ms FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4);
```
### Requests
```sql
SELECT date_bin($5::interval,start_time_unix_nano) AS at, deployment_environment, count(*) AS requests FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY at,deployment_environment ORDER BY at,deployment_environment LIMIT 20001;
```
### Error rate
```sql
SELECT date_bin($5::interval,start_time_unix_nano) AS at, deployment_environment, 100.0 * count(*) FILTER (WHERE status_code = 2) / nullif(count(*),0) AS error_rate FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY at,deployment_environment ORDER BY at,deployment_environment LIMIT 20001;
```
### Latency
```sql
SELECT date_bin($5::interval,start_time_unix_nano) AS at, deployment_environment, percentile_cont(0.5) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) / 1e6 AS p50_ms, percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) / 1e6 AS p95_ms FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY at,deployment_environment ORDER BY at,deployment_environment LIMIT 20001;
```
### Services
```sql
WITH spans AS (SELECT service_name,service_version,deployment_environment,count(*) FILTER (WHERE parent_span_id IS NULL) AS requests,count(*) FILTER (WHERE parent_span_id IS NULL AND status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) FILTER (WHERE parent_span_id IS NULL) / 1e6 AS p95_ms,max(start_time_unix_nano) AS latest FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY service_name,service_version,deployment_environment), logs AS (SELECT service_name,service_version,deployment_environment,count(*) FILTER (WHERE severity_number >= 17) AS error_logs,max(time_unix_nano) AS latest FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY service_name,service_version,deployment_environment), metrics AS (SELECT service_name,service_version,deployment_environment,max(time_unix_nano) AS latest FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY service_name,service_version,deployment_environment), identities AS (SELECT service_name,service_version,deployment_environment FROM spans UNION SELECT service_name,service_version,deployment_environment FROM logs UNION SELECT service_name,service_version,deployment_environment FROM metrics) SELECT i.*,s.requests,s.errors,s.p95_ms,l.error_logs,greatest(s.latest,l.latest,m.latest) AS latest FROM identities i LEFT JOIN spans s ON s.service_name IS NOT DISTINCT FROM i.service_name AND s.service_version IS NOT DISTINCT FROM i.service_version AND s.deployment_environment IS NOT DISTINCT FROM i.deployment_environment LEFT JOIN logs l ON l.service_name IS NOT DISTINCT FROM i.service_name AND l.service_version IS NOT DISTINCT FROM i.service_version AND l.deployment_environment IS NOT DISTINCT FROM i.deployment_environment LEFT JOIN metrics m ON m.service_name IS NOT DISTINCT FROM i.service_name AND m.service_version IS NOT DISTINCT FROM i.service_version AND m.deployment_environment IS NOT DISTINCT FROM i.deployment_environment ORDER BY s.errors DESC NULLS LAST,i.service_name,i.service_version,i.deployment_environment LIMIT 51;
```
### Error-log total
```sql
SELECT count(*) AS error_logs FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND severity_number >= 17 AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4);
```
### Recent root failures
```sql
SELECT encode(trace_id,'hex') AS trace_id,encode(span_id,'hex') AS span_id,name,service_name,service_version,deployment_environment,start_time_unix_nano,duration_nano,status_message FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) AND status_code = 2 ORDER BY start_time_unix_nano DESC,trace_id,span_id LIMIT 6;
```
### Selector service_name from bifrost.traces.spans
```sql
SELECT service_name FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND service_name IS NOT NULL AND ($3::text IS NULL OR service_name > $3) GROUP BY service_name ORDER BY service_name LIMIT 201;
```
### Selector service_name from bifrost.logs.records
```sql
SELECT service_name FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND service_name IS NOT NULL AND ($3::text IS NULL OR service_name > $3) GROUP BY service_name ORDER BY service_name LIMIT 201;
```
### Selector service_name from bifrost.metrics.points
```sql
SELECT service_name FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND service_name IS NOT NULL AND ($3::text IS NULL OR service_name > $3) GROUP BY service_name ORDER BY service_name LIMIT 201;
```
### Selector deployment_environment from bifrost.traces.spans
```sql
SELECT deployment_environment FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND deployment_environment IS NOT NULL AND ($3::text IS NULL OR deployment_environment > $3) GROUP BY deployment_environment ORDER BY deployment_environment LIMIT 201;
```
### Selector deployment_environment from bifrost.logs.records
```sql
SELECT deployment_environment FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND deployment_environment IS NOT NULL AND ($3::text IS NULL OR deployment_environment > $3) GROUP BY deployment_environment ORDER BY deployment_environment LIMIT 201;
```
### Selector deployment_environment from bifrost.metrics.points
```sql
SELECT deployment_environment FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND deployment_environment IS NOT NULL AND ($3::text IS NULL OR deployment_environment > $3) GROUP BY deployment_environment ORDER BY deployment_environment LIMIT 201;
```
### Coverage bifrost.traces.spans
```sql
SELECT service_name,service_version,deployment_environment,count(*) AS records,max(start_time_unix_nano) AS latest FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY service_name,service_version,deployment_environment ORDER BY service_name,service_version,deployment_environment LIMIT 201;
```
### Coverage bifrost.logs.records
```sql
SELECT service_name,service_version,deployment_environment,count(*) AS records,max(time_unix_nano) AS latest FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY service_name,service_version,deployment_environment ORDER BY service_name,service_version,deployment_environment LIMIT 201;
```
### Coverage bifrost.metrics.points
```sql
SELECT service_name,service_version,deployment_environment,count(*) AS records,max(time_unix_nano) AS latest FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) GROUP BY service_name,service_version,deployment_environment ORDER BY service_name,service_version,deployment_environment LIMIT 201;
```
### Exact reporting-Service count
```sql
SELECT count(*) AS reporting_services FROM (SELECT service_name,service_version,deployment_environment FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) UNION SELECT service_name,service_version,deployment_environment FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4) UNION SELECT service_name,service_version,deployment_environment FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4)) AS identities;
```
### Metric-point total
```sql
SELECT count(*) AS points FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND ($3::text IS NULL OR service_name = $3) AND ($4::text IS NULL OR deployment_environment = $4);
```

The Services panel joins homogeneous per-source identity aggregates so log-only/metric-only rows remain, with NULL missing-source measures, and displays at most 50. Root-derived requests/errors/latency still use the same roots as the charts; zero roots is not a measured latency. This domain join serves one panel, without row tags or packed shapes. One cards.lookup decorates the visible Services with exact refs and include_inbound false; invalid observed versions are not registry filters. No name_version, selected-first sort or capped-list total. Coverage joins only already aggregated keys for presentation; do not recompute figures in the browser. Source denial is not zero coverage.

## Traces, Logs and renderer

### Trace list
```sql
SELECT start_time_unix_nano,name,service_name,service_version,deployment_environment,duration_nano,status_code,encode(trace_id,'hex') AS trace_id,encode(span_id,'hex') AS span_id FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND ($3::text IS NULL OR service_name = $3) ORDER BY start_time_unix_nano DESC,trace_id,span_id LIMIT 51;
```
### Span/log list
```sql
SELECT time_unix_nano,observed_time_unix_nano,wyrd_request_id,severity_number,severity_text,service_name,service_version,deployment_environment,body_text FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz ORDER BY time_unix_nano DESC,observed_time_unix_nano,wyrd_request_id LIMIT 51;
```
### One facet
```sql
SELECT service_name,count(*) AS records FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz GROUP BY service_name ORDER BY records DESC,service_name LIMIT 11;
```
### One stat scalar
```sql
SELECT count(*) AS records,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz;
```
### One stat timeline
```sql
SELECT date_bin($3::interval,start_time_unix_nano) AS at,count(*) AS records,count(*) FILTER (WHERE status_code = 2) AS errors FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz GROUP BY at ORDER BY at LIMIT 201;
```
### Counts for displayed traces
```sql
SELECT encode(trace_id,'hex') AS trace_id,count(*) AS spans,count(*) FILTER (WHERE status_code = 2) AS errors FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND trace_id IN (decode($3,'hex'),decode($4,'hex')) GROUP BY trace_id ORDER BY trace_id LIMIT 51;
```
### Full waterfall
```sql
SELECT encode(span_id,'hex') AS span_id,encode(parent_span_id,'hex') AS parent_span_id,name,service_name,start_time_unix_nano,duration_nano,status_code FROM bifrost.traces.spans WHERE trace_id = decode($1,'hex') ORDER BY start_time_unix_nano,span_id LIMIT 10001;
```
### Exact span
```sql
SELECT * FROM bifrost.traces.spans WHERE trace_id = decode($1,'hex') AND span_id = decode($2,'hex') LIMIT 2;
```

List/facet/stat variants use their own real table/time and validated selected fields, with one statement per panel. For trace investigations, an any-span match supplies a homogeneous trace-ID subquery; Overview never uses it. Full-trace identity-only reads need the approved exception when trusted lifetime bounds are absent, and reject ceiling+1 rather than silently truncate. Preserve point values and server order using recordedSeries; remove generic sums/ranks/tail folding. Explicit Verify other-series behavior stays in its chart query.

## Plain metric panels

The following are the supported scalar mean, scalar latest, scalar summary and delta-counter rate panels; choose the matching metric identity/type/unit. Use one query per panel, preserving separate series. The scalar percentile example applies only to scalar sample distributions explicitly so labeled, never to histogram_count/sum. Cumulative and histogram derived views require the explicit raw-only disposition in proposal.md; absent that ruling this part is blocked, not permission for a workaround.

```sql
-- Gauge mean timeline.
SELECT date_bin($4::interval,time_unix_nano) AS at,series_id,avg(coalesce(CAST(int_value AS DOUBLE),double_value)) AS value FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND ($5::text IS NULL OR service_name = $5) AND ($6::text IS NULL OR service_version = $6) AND ($7::text IS NULL OR deployment_environment = $7) AND ($8::text IS NULL OR workload_card_uid = $8) AND ($9::text IS NULL OR subject_card_uid = $9) AND metric_type = 'gauge' GROUP BY at,series_id ORDER BY at,series_id LIMIT 10001;
-- Gauge latest timeline.
SELECT date_bin($4::interval,time_unix_nano) AS at,series_id,last_value(coalesce(CAST(int_value AS DOUBLE),double_value) ORDER BY time_unix_nano) AS value FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND ($5::text IS NULL OR service_name = $5) AND ($6::text IS NULL OR service_version = $6) AND ($7::text IS NULL OR deployment_environment = $7) AND ($8::text IS NULL OR workload_card_uid = $8) AND ($9::text IS NULL OR subject_card_uid = $9) AND metric_type = 'gauge' GROUP BY at,series_id ORDER BY at,series_id LIMIT 10001;
-- Gauge range summary, distinct from bucket averages.
SELECT series_id,last_value(coalesce(CAST(int_value AS DOUBLE),double_value) ORDER BY time_unix_nano) AS latest,max(coalesce(CAST(int_value AS DOUBLE),double_value)) AS maximum,avg(coalesce(CAST(int_value AS DOUBLE),double_value)) AS mean FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND ($5::text IS NULL OR service_name = $5) AND ($6::text IS NULL OR service_version = $6) AND ($7::text IS NULL OR deployment_environment = $7) AND ($8::text IS NULL OR workload_card_uid = $8) AND ($9::text IS NULL OR subject_card_uid = $9) AND metric_type = 'gauge' GROUP BY series_id ORDER BY series_id LIMIT 51;
-- Scalar sample percentile, explicitly labeled sample p95.
SELECT date_bin($4::interval,time_unix_nano) AS at,series_id,approx_percentile_cont(coalesce(CAST(int_value AS DOUBLE),double_value),0.95) AS p95 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND ($5::text IS NULL OR service_name = $5) AND ($6::text IS NULL OR service_version = $6) AND ($7::text IS NULL OR deployment_environment = $7) AND ($8::text IS NULL OR workload_card_uid = $8) AND ($9::text IS NULL OR subject_card_uid = $9) AND metric_type = 'gauge' GROUP BY at,series_id ORDER BY at,series_id LIMIT 10001;
-- Delta counter rate, $10 is the actual bucket width in seconds.
SELECT date_bin($4::interval,time_unix_nano) AS at,series_id,sum(coalesce(CAST(int_value AS DOUBLE),double_value)) / $10::double AS rate FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND ($5::text IS NULL OR service_name = $5) AND ($6::text IS NULL OR service_version = $6) AND ($7::text IS NULL OR deployment_environment = $7) AND ($8::text IS NULL OR workload_card_uid = $8) AND ($9::text IS NULL OR subject_card_uid = $9) AND metric_type = 'sum' AND aggregation_temporality = 1 AND is_monotonic GROUP BY at,series_id ORDER BY at,series_id LIMIT 10001;
-- Raw metric evidence preserves native histogram/cumulative fields.
SELECT time_unix_nano,series_id,metric_type,aggregation_temporality,int_value,double_value,histogram_count,histogram_sum,explicit_bounds,bucket_counts FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND ($5::text IS NULL OR service_name = $5) AND ($6::text IS NULL OR service_version = $6) AND ($7::text IS NULL OR deployment_environment = $7) AND ($8::text IS NULL OR workload_card_uid = $8) AND ($9::text IS NULL OR subject_card_uid = $9) ORDER BY time_unix_nano DESC,series_id LIMIT 51;
```

## Verify SQL without a new execution-row API

Use the existing viewer Bifrost query transport. Inline the following private CTE for each independent panel; it is not a persisted relation/view/function or new response contract. Lifecycle and checkpoint are different: newest status by time/event ID, selected terminal result by checkpoint sequence. Accepted range is independent of completion range; $3/$4 are actual retained-history bounds and a fixed inspection cut. If no real lower bound exists, omit it only under the approved exception. Append every mock filter before paging/aggregation. No hour slack, queue reads or results-only outcomes.

```sql
WITH accepted AS (SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz), lifecycle AS (SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status FROM bifrost.verification.execution_events WHERE event = 'status' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), checkpoint AS (SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), executions AS (SELECT i.*,r.result_id,r.verdict,r.ended_at,CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id) AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz)
SELECT * FROM executions WHERE ($5::text IS NULL OR status = $5) AND ($6::text IS NULL OR verdict = $6) AND ($7::timestamptz IS NULL OR (recorded_at,execution_id) < ($7,$8)) ORDER BY recorded_at DESC,execution_id DESC LIMIT 51;
```
### One metadata facet (instantiate once per allowed mock field)
```sql
WITH accepted AS (SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz), lifecycle AS (SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status FROM bifrost.verification.execution_events WHERE event = 'status' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), checkpoint AS (SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), executions AS (SELECT i.*,r.result_id,r.verdict,r.ended_at,CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id) AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz)
SELECT status,count(*) AS executions FROM executions GROUP BY status ORDER BY executions DESC,status LIMIT 11;
```
### Verdict timeline
```sql
WITH accepted AS (SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz), lifecycle AS (SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status FROM bifrost.verification.execution_events WHERE event = 'status' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), checkpoint AS (SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), executions AS (SELECT i.*,r.result_id,r.verdict,r.ended_at,CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id) AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz)
SELECT date_bin($5::interval,recorded_at) AS at,coalesce(verdict,'none') AS verdict,count(*) AS executions FROM executions GROUP BY at,coalesce(verdict,'none') ORDER BY at,verdict LIMIT 1001;
```
### Verifier timeline with explicit top-three and other
```sql
WITH accepted AS (SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz), lifecycle AS (SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status FROM bifrost.verification.execution_events WHERE event = 'status' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), checkpoint AS (SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), executions AS (SELECT i.*,r.result_id,r.verdict,r.ended_at,CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id) AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz), top_verifiers AS (SELECT verifier_card_uid,count(*) AS n FROM executions GROUP BY verifier_card_uid ORDER BY n DESC,verifier_card_uid LIMIT 3) SELECT date_bin($5::interval,recorded_at) AS at,CASE WHEN verifier_card_uid IN (SELECT verifier_card_uid FROM top_verifiers) THEN verifier_card_uid ELSE 'other' END AS verifier,count(*) AS executions FROM executions GROUP BY at,verifier ORDER BY at,verifier LIMIT 1001;
```
### Failed requirement facet after approved typed-list addition
```sql
WITH accepted AS (SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz), lifecycle AS (SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status FROM bifrost.verification.execution_events WHERE event = 'status' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), checkpoint AS (SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), executions AS (SELECT i.*,r.result_id,r.verdict,r.ended_at,CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id) AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz), failures AS (SELECT e.execution_id,unnest(o.failed_requirement_ids) AS requirement_id FROM executions e JOIN bifrost.verification.execution_outputs o ON o.result_id = e.result_id WHERE o.ended_at >= $3::timestamptz AND o.ended_at < $4::timestamptz) SELECT requirement_id,count(DISTINCT execution_id) AS executions FROM failures GROUP BY requirement_id ORDER BY executions DESC,requirement_id LIMIT 11;
```

Failed filtering uses EXISTS on the typed failure rows before the outer LIMIT/grouping; bind selected IDs, never fetch candidates and filter in TypeScript. Failed cells use one output set read for the displayed selected result IDs, with output grants checked independently; without that grant show a denied field, and refuse the Failed facet. Repository uses origin=pull_request and trusted subject_kind/name/version. PR metadata uses the frozen table's typed membership, not input JSON. Add one homogeneous pr_members CTE expanding frozen_members over actual retained bounds, join its execution_id to accepted.execution_id, and apply provider host/repository_id/pr_number/generation filters before paging. Never infer a PR identity from a Card name alone.


### Output-dependent filtered list and Repository facet
```sql
WITH accepted AS (SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz), lifecycle AS (SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status FROM bifrost.verification.execution_events WHERE event = 'status' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), checkpoint AS (SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), executions AS (SELECT i.*,r.result_id,r.verdict,r.ended_at,CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id) AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz)
SELECT e.* FROM executions e WHERE EXISTS (SELECT 1 FROM bifrost.verification.execution_outputs o WHERE o.result_id = e.result_id AND o.ended_at >= $3::timestamptz AND o.ended_at < $4::timestamptz AND array_has(o.failed_requirement_ids,$5)) ORDER BY e.recorded_at DESC,e.execution_id DESC LIMIT 51;
WITH accepted AS (SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz), lifecycle AS (SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status FROM bifrost.verification.execution_events WHERE event = 'status' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), checkpoint AS (SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), executions AS (SELECT i.*,r.result_id,r.verdict,r.ended_at,CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id) AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz)
SELECT subject_name,count(*) AS executions FROM executions WHERE origin = 'pull_request' AND subject_kind = 'Repository' GROUP BY subject_name ORDER BY executions DESC,subject_name LIMIT 11;
WITH accepted AS (SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz), lifecycle AS (SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status FROM bifrost.verification.execution_events WHERE event = 'status' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), checkpoint AS (SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM accepted) GROUP BY execution_id), executions AS (SELECT i.*,r.result_id,r.verdict,r.ended_at,CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id) AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz), pr_members AS (SELECT host,repository_id,pr_number,generation,unnest(frozen_members) AS member FROM bifrost.github.pull_request_reviews WHERE observed_at >= $3::timestamptz AND observed_at < $4::timestamptz) SELECT p.host,p.repository_id,p.pr_number,count(*) AS executions FROM executions e JOIN pr_members p ON p.member['execution_id'] = e.execution_id GROUP BY p.host,p.repository_id,p.pr_number ORDER BY executions DESC,p.host,p.repository_id,p.pr_number LIMIT 11;
```

## PR generations and member inspection

### PR history
```sql
SELECT generation,observed_at,head_sha,title,full_name,admission_cause,repository_policy_ref,request_key,delivery_id,cardinality(frozen_members) AS member_count FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz AND ($6::timestamptz IS NULL OR observed_at < $6 OR (observed_at = $6 AND generation < $7)) ORDER BY observed_at DESC,generation DESC LIMIT 51;
```
### PR current
```sql
SELECT generation,observed_at,head_sha,title,full_name,admission_cause,repository_policy_ref,request_key,delivery_id FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz ORDER BY observed_at DESC,generation DESC LIMIT 1;
```
### Exact generation
```sql
SELECT generation,observed_at,head_sha,title,full_name,admission_cause,repository_policy_ref,request_key,delivery_id FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz AND generation = $6 LIMIT 1;
```
### Frozen member page
```sql
SELECT position,member FROM ( SELECT unnest(generate_series(1,CAST(cardinality(frozen_members) AS BIGINT))) AS position,unnest(frozen_members) AS member FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz AND generation = $6 ) members WHERE position > coalesce($7,0) ORDER BY position LIMIT 51;
```

History, current and exact pin are independent. Pins carry generation and trusted observed_at; history continuation never changes current. Page frozen members by immutable binding order, preserving refusals and exact refs; use the existing bounded member reader from CLOSE-1 for only that visible page. Frozen identity metadata used by Verify is joined before filtering/paging, under its own Repository-parent grant. No whole nested member/output response. The member-order UNNEST is actual typed membership, not metric arithmetic or panel packing.

## Deletions, salvage and fixed budgets

Delete-list.md assigns all Overview root repair/flags, name_version, Verify facet tags, stale PR JSON, review-set grouping, member fan-out, signal-stat/facet packing, browser chart math and SQL-shape tests here. Reuse only TASK-002 bf04f2c1d's exact-ref descriptions; PR-REVIEWS 87d8ff51b/d3ccdb82e's provider history/pin behavior; VERIFY c0656a7c5/0ce2116de's recorded labels/bounded member consumer. No packed SQL or missing lookupCards import comes along.

Static before → proposed data ceilings: Overview 5 Bifrost plus variable registry batching → 18 Bifrost plus one exact-ref lookup, two dependent waves. Verify list plus packed discovery 2 Bifrost → list, ten facets, two charts, one displayed-output set read: 14 Bifrost; top-three selection is inside that chart, not another request. Metadata panels run without output reads; output-dependent panels independently refuse if denied. PR history/pin/member 3 Bifrost → history/current/pin/member selection and one member set read: at most 5 Bifrost, fixed at 1/50 members and 10/10,000 retained generations. Traces/Logs → one list, two reads per displayed stat, one per facet, and one batched displayed-trace count; no per-row inspection. Metrics → one identity page, one query per displayed measure, one summary, one raw page and one per displayed facet; maximum 12 metric identities at a time, no all-series discovery. Continuation fetches only its list page. Record shared-layout/permission/control totals rather than inventing whole-page measurements.

Scenarios: root belongs to one Service while a child names another; unequal group sizes and percentiles; denied signal alongside available sources; missing signal versus zero; status/checkpoint disagreement and orphan result; direct and queued executions; Failed/Repository filtering before LIMIT; PR pin outside history page; fixed session summary work; exact raw/scalar metric datasets; no histogram-derived claim. Rewrite packing regexes, flags and generic-sum tests in existing ui-pages, ui-library, ui-fixtures and integration files, as enumerated in delete-list.md.

## Acceptance and evidence

Compare every owned panel with its mock first: content, fields, ordering, links, selections, paging, empty/denied/error states and exact Open in Query SQL/binds. The Query console preserves authored SQL; do not apply built-in query restrictions to users' queries.

Use existing StatementCapture at 1 and 50 displayed rows, including whole shared layouts. Record total HTTP, PostgreSQL data/control/permission statements, Bifrost statements and sequential waves separately; the declared data ceiling never grows with rows. Continuation reads only its page. Existing authorization/control statements are counted, not called zero. Record exact commands and candidate identity, without inventing execution evidence.

For each changed Bifrost shape, EXPLAIN on multi-day published plus live data demonstrates time-partition and stamped-dimension/file pruning. Approved identity-only investigations demonstrate identity/Bloom pruning and explicitly state unavailable time bounds. PostgreSQL EXPLAIN on a large fixture demonstrates the intended existing identity/list/binding index; semantic version ordering may sort the indexed family. No per-row read/count subplans or no-sort requirement on analytical Bifrost queries. Never weaken a test to pass.

Run the narrowest existing mise lanes and exact nextest selector for each named Rust test. Reuse the native harness; no new framework, benchmark or synthetic host load. Rewrite packing assertions as population/order/permission/budget behavior at their owner. Return implementation and evidence to the maintainer. After two FIX_REQUIRED reviews, stop and escalate the design; do not initiate another review or add machinery.

Path roots: tables/, oracle/, catalog/ mean crates/vala/vala-bifrost-redux/src/; components/, verification/, scribe_outbox.rs mean crates/wyrd/wyrd-server/src/; migrations/ and queries/ mean crates/wyrd/wyrd-sql/migrations/ and crates/wyrd/wyrd-sql/src/queries/. Pinned dependency files are under DataFusion revision 1a0f1af0bc6ce686e5fd25aaee000bd88f6ca17a; source declarations were inspected, no SQL execution is claimed.
