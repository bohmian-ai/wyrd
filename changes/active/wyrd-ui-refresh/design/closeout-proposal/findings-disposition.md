# Findings disposition and final query sets

Status: proposed; static verification only.

## Evidence notation and scope

All core citations refer to change/wyrd-ui-refresh at bce7e1c5a. L = crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib; H = crates/wyrd/wyrd-server/wyrd-ui/src/lib; R = crates/wyrd/wyrd-server/wyrd-ui/src/routes; S = crates/wyrd/wyrd-server/src; Q = crates/wyrd/wyrd-sql/src/queries; B = crates/vala/vala-bifrost-redux/src/tables; M = changes/active/wyrd-ui-refresh/design/mock/src. Migration filenames mean crates/wyrd/wyrd-sql/migrations. These are path abbreviations, not aliases in production. Branch salvage citations name their branch explicitly. Authority document sections are identified by title. No execution/EXPLAIN result is claimed.

## Schema and SQL corrections

- Verified: workload_card_uid, subject_card_uid, run_id, sub_principal_id, act_principal_id, wyrd_request_id and wyrd_ingested_at are managed UTF-8 identities/time. There is no Bifrost tenant_id column. Tenant ownership comes from authenticated table binding. B/managed_columns.rs:62-86; architecture/bifrost-design.md, Managed columns and Query authorization.
- Verified: the trace table is bifrost.traces.spans, not bifrost.telemetry.spans. Its time is start_time_unix_nano, a timestamp despite the name; duration_nano is Int64. Root parent_span_id is null; status_code is nullable Int32. Error value 2 agrees with the canonical OTLP status enum and existing ERROR. B/traces/spans.rs:76-91,161-184; H/overview.ts:65-67. Logs are bifrost.logs.records with time_unix_nano and severity_number; metrics are bifrost.metrics.points with time_unix_nano. B/logs/records.rs:25-85; B/metrics/points.rs:112-139.
- Verified: metrics have int_value, double_value, series_id, start_time_unix_nano, metric_type, aggregation_temporality, is_monotonic, histogram_count/sum, explicit_bounds and bucket_counts. They do not have a generic value column. B/metrics/points.rs:112-139 and series attribution; L/observe.ts:616-620. Delta temporality is 1, cumulative 2; rates must handle reset/start and series identity. L/observe.ts:578-599,608-623,834-845.
- Verified: results has result_id, execution_id, execution_status, verdict, verifier_version, verifier_card_uid, binding_id, group_id, trigger_identity, window_start/end, started_at/ended_at, shared stamped dimensions and managed columns. It currently lacks verifier_ref; that is named salvage, not a core column today. B/verification/results.rs:47-81. Outputs has result_id, execution_id, ended_at and output Variant. Inputs has execution_id, verifier_card_uid, binding_id, group_id, origin, queue_execution, inputs, activation, recorded_at. Events has sequence, event, status, value, occurred_at. B/verification/execution_outputs.rs:50-68; execution_inputs.rs:56-83; execution_events.rs:50-82.
- Verified correction after inspecting both producers: checkpoint events select results by sequence; separate status events carry lifecycle status by occurred_at. Checkpoint status is running/terminal, not the public lifecycle enum. S/verification/results.rs:458-478; S/scribe_outbox.rs:645-695; architecture/bifrost-design.md:490-496. B/verification/execution_events.rs:18-31 describes checkpoints incompletely; it does not override the architecture or lifecycle producer. Keep both independent event meanings in E0.
- Verified: result_features is not a physical table and is not needed. Output contains drift detail. Raw observations are bifrost.drift.observations. B/drift/mod.rs; B/verification/execution_outputs.rs:18-28; architecture/bifrost-design.md, Verifier result recording, specifically :461-466.
- Verified: gateway requested_deployment, requested_model struct, started_at, terminal_at, outcome, refused, usage list, cost/currency exist. Cost/quantity are strings requiring DECIMAL casts. B/gateway/calls.rs:149-210 and usage_type. Audit SQL must not replace requested_model with a nonexistent flat model column.
- Verified: current_tenant() exists in migration 20260601000000_platform.sql:28-33. Do not add manual tenant predicates on TenantConn paths: narrower crates/wyrd/wyrd-sql/AGENTS.md, Queries forbids them. Keep joins' tenant equality and RLS, and apply viewer visibility before grouping/selection.
- Verified: version_major/minor/patch and version_is_prerelease exist, migration 20260601000006_cards.sql:23-32. Later migration 20260601000014_card_declaration_operations.sql:54-68 expands statuses to pending/active/deprecated/failed/expired/deleted; 20261024000000_flat_card_identity.sql:13-25 defines current live identity/latest indexes. Live exact refs exclude deleted/failed/expired; general inventory currently excludes deleted only. Do not silently change inventory lifecycle semantics to match an audit example. Q/cards/list.rs:129-145; implementation-plan.md, Card read by reference ruling.
- Verified: description is not a wyrd.cards column. Project Service description from spec ->> 'description', conditional on kind. Q/cards/lookup.rs and CardSummary projection. No manual description column or name_version field is introduced.
- Verified: DataFusion is pinned to the repository revision at Cargo.toml:306-316. Its percentile_cont implementation documents both percentile_cont(x,p) and percentile_cont(p) WITHIN GROUP (ORDER BY x); both audit forms are supported. Prefer the ordered-set form below and CAST duration to DOUBLE before interpolation. Dependency datafusion/functions-aggregate/src/percentile_cont.rs:105-122, pinned by change/wyrd-ui-refresh Cargo.toml:306. Default functions are registered by OracleSessionTemplate, oracle/session.rs:20-25. date_bin, date_trunc, count FILTER, windows, UNNEST for typed Arrow lists, encode/decode, cardinality and Variant ->/->>/to_json are existing primitives; L/observe.ts:616-630,832-845; pinned dependency datafusion/functions-variant/src/lib.rs:34-45. No claim that UNNEST works on a Variant requirements array: only typed lists are established. No fictional execution_rows physical table or custom tenant function is used below.

## All 28 findings

Each SQL identifier refers to the complete statements or final code below. Before/after counts are static data-query counts, not measured whole-request counts. Shared auth/BEGIN/SET/COMMIT and metadata are separately captured during implementation; they are never disguised as zero SQL. Every item uses the page budget table below.

| Audit | Disposition against core | User-visible effect and final treatment | Owner and counts |
|---|---|---|---|
| 1 | Right. L/observe.ts:145,1247-1253,1319-1329. | Child membership attributes requests to the wrong Service. Delete rootsOf and trace join; O1-O5 select roots by stamped Service/environment. No dedup. | CLOSE-04; Overview budget. |
| 2 | Right. L/observe.ts:1287-1329,1390-1443. | Caps masquerade as complete counts/choices and lose global ordering. O5 is the root Services page; O8-O15 are independent selectors/coverage/scalars. Selection is WHERE. | CLOSE-04; Overview budget. |
| 3 | Right for core only. R/t/[tenantKey]/+page.server.ts:48-57. | Highest version/family can be absent. V1 returns one highest readable stable version per family; count separately. Audit's description column is corrected to spec extraction and manual tenant predicate removed. | CLOSE-07/08; Home budget. |
| 4 | Partly right. H/subject-host.ts:37-49,64-69; H/overview.ts:464-475. | Unbounded related-page requests and busy checks crowd other checks out. D1 latest-per-key over one explicit reader page; D2 selected history; no cursor exhaustion. Older global-top-30 ruling needs P3 revision. | CLOSE-09; Data budget. |
| 5 | Partly right; data-unavailable inference wrong. H/overview.ts:441-445,478-500. | JSON substring matches unrelated content and consumes LIMIT. Delete LIKE and its defense; use exact Verifier/binding, typed output decode, D1-D2. No new table. Source is already execution_outputs. | CLOSE-09; Model/Data budget. |
| 6 | Right. L/observe.ts:1725-1745,1767,1773-1776. | A large generation hides older generations; millisecond guess misses members. P1-P4 query the kept table and exact generation. E0 hydrates a bounded member page. | CLOSE-03; PR budget. |
| 7 | Not a core finding. Branch-only reviewRead packing. | Disposition and fix solely in BRANCH SALVAGE; never port packed SQL. Core defect is 6. | CLOSE-03; PR budget. |
| 8 | Right. L/execution.ts:234-237. | Up to 50 inspections, then missing member status. Replace MEMBER_READS and fan-out with bounded owner member page using E0. | CLOSE-02; session-member budget. |
| 9 | Right. H/verify-host.ts:14; L/schemas.ts:332-337. | Missing Failed requirement and Repository facets/Failed cells. E1-E4 and server typed failed projection; grants checked before source reads. | CLOSE-02; Verify budget. |
| 10 | Right core: L/cards.ts:75-94; Q/cards/list.rs:117. Branch predecessor assessed only in salvage. | Local sort of incomplete pages cannot yield semantic order. V2/V3 and P1; build metadata ignored in precedence. | CLOSE-07; version budget. |
| 11 | Wrong as a core finding: L/cards.ts:124-145 already reads the cursor once. | Keep integrated cursor behavior; branch replay loop is not adopted. | No core change; CLOSE-07 regression case, one list SELECT plus existing SET. |
| 12 | Right. H/overview.ts:125-189. | Multiple result shapes couple unrelated panel failure/meaning. A1-A3 separate workload, subject, binding counts; A7 action report page. | CLOSE-08; Home/Service budgets. |
| 13 | Right. H/overview.ts:207-233,247-259. | Whole/bucket protocol creates unnecessary interpretation. A4/A5 activity, A6 observed scalar/timeline; exact range percentile never averaged from buckets. | CLOSE-08; Home budget. |
| 14 | Partly right. Core H/overview.ts:312-383; R/t/[tenantKey]/cards/detail/ServiceOverview.svelte:147-155. | Delete this Service/other-subject rows. Keep mock no-component row. S1 groups only declared UID or null; S2 Service Signals separate. Branch paging belongs only in salvage. | CLOSE-08; Service budget. |
| 15 | Right. H/overview.ts:401-412. | One failed union hides available source summaries; null padding/source tags unnecessary. M1-M3 independent queries. | CLOSE-09; Model budget. |
| 16 | Right on packing. L/observe.ts:236-286,316-369,1098-1120. | Stats/facets are hard to inspect; independent read failure collapses sections. T1-T6 one query per panel. Trace investigation membership remains legitimate and is not D1 Overview attribution. | CLOSE-05; signals budgets. |
| 17 | Right on packing, incomplete on lifecycle. L/observe.ts:1552-1585,1606-1652; L/schemas.ts:279. | Split facets and timelines, preserve top-three-plus-other within that chart only. Use E0, not results-only; status events are retained; only bounds/ownership change. | CLOSE-02; Verify budget. |
| 18 | Right. H/gateway.ts:68-93,148-187. | Marker usage rows and five grouping shapes obscure counts/cost. G1-G7 distinct panel reads; UNNEST only for tokens. | CLOSE-11; Gateway budget. |
| 19 | Partly right. L/plot.ts:43-75 aggregates/ranks/folds; :90-103's recordedSeries already preserves points except sorting. | Reuse recordedSeries, remove sorting when SQL orders. Do not sum latency/gauges or fold generic tails. Explicit Verify other is retained at its chart owner. | CLOSE-05; renderer zero statements. |
| 20 | Partly right. L/observe.ts:601-630 already computes counter math in SQL; :923-987 computes histogram plots in browser. | Counter semantics cannot become avg(value). N1-N4 keep domain normalization, separate result shapes; remove browser histogramWindows/bucketPercentile. Q4 settles SQL/server ownership. | CLOSE-06; Metrics budget. |
| 21 | Partly right. H/service-charts.ts:72-75,95-104,148-175. | Unbounded metric discovery and floating money; generated region itself is in mock. C1, N1-N4 and G5; P11 explicitly revises earlier permission to sum buckets. | CLOSE-10; Charts budget. |
| 22 | Right. S/components/rum/sql.rs:107-151. | section/conditional keys couple unrelated metrics. U1-U4 independent vital/resource/support/sampling queries, retain latest per view. | CLOSE-12; RUM budget. |
| 23 | Partly right. Q/gateway.rs:246-287,327-399. | SQL envelopes mix page/drawer results. J1-J4 ordinary rows; server composes sections. Do not remove admission snapshot or bounded pricing owner. Recursive walk is unnecessary unless a new measured reason is approved. | CLOSE-11; admin budgets. |
| 24 | Partly right. Q/cards/lookup.rs:367-442. | Synthetic empty count row and version arrays unnecessary; repository reach/selected policy/readiness are real behavior. K1 retains the domain join, K2 counts separately; no plain SELECT can discard visibility or undeclared rows. | CLOSE-14; repositories budget. |
| 25 | Right core correlated roles/counts: Q/auth/principal_directory.rs:50-75; Q/auth/roles.rs:58-70. Branch access envelope only in salvage. | Repeated per-row subplans; use bounded principal page plus set-based assignments and one role GROUP BY. J5-J7. No claim a single command means constant work. | CLOSE-13; principals budget. |
| 26 | Partly right. Q/analytics.rs:471-519,526-546,597-621. | Unpaged collections and opened tag removed. QueryBuilder for validated optional predicates is not alone a defect; don't replace indexed predicates with an all-purpose OR query that loses plans. Reuse ASSET_AT_SQL/PINS_SQL, Y1-Y3. | CLOSE-14; analytics budget. |
| 27 | Right with exception needed. L/observe.ts:1860-1889; L/execution.ts:103-110. | Full evidence needs SQL ceilings and trusted time, not fake windows. T7-T8, D2 and P3. Identity-only exception P10 makes unavailable time metadata explicit. | CLOSE-03/05/09; identity budget. |
| 28 | Right for implementation pins; too broad about meaningful membership assertions. H/ui-pages.test.ts:989-997,1159,2023-2035; H/ui-library.test.ts:308,1504-1516; H/gateway.test.ts:119-129; S/components/rum/sql.rs:162-200. | Delete packing regex/marker/one-scan assertions; retain population semantics, bind safety and budget ceilings. Don't delete trace-membership behavior simply because a fixture contains its SQL. | Every owning page task; no production statements. |

## Mock-gap rows, all seven

| Row | Verified comparison and ruling | Final treatment and owner |
|---|---|---|
| Home action detail | M/pages/Home.svelte:24-37 vs R/t/[tenantKey]/+page.svelte:114-116. Right. | P2; A7 server typed requirement detail; CLOSE-08. |
| Overview population | M/observe/Overview.svelte, Requests caption; L/observe.ts:1247-1329. Right. | Settled D1; O1-O5 root stamped Service population; CLOSE-04. |
| Verify Failed/Repository | verification-workflow-ui mock Verify.svelte:30-31,182 vs L/schemas.ts:332-337. Right. | P5/P6, E0-E4; CLOSE-02. |
| Service Charts drift/custom metrics | M/pages/ServiceCharts.svelte:169-182,269-276 vs H/service-charts.ts:54-105. Partly right. | Restore drift; retain Custom metrics because it is in mock; page names; D2/C1/N/G5; CLOSE-10. |
| Service Overview subjects | M/pages/Service.svelte:220 includes no component; ServiceOverview.svelte:147-155 adds other rows. Partly right. | Settled Q3: declared plus no component, one subject grouping; delete only this Service/other rows; CLOSE-08. |
| Model/Data latest checks | M/pages/Data.svelte:61-97; M/pages/Model.svelte:117-141 vs H/overview.ts:464-475. Right. | P3; latest selected report per check on explicit reader page, separate history; CLOSE-09. |
| Histogram Open in Query | L/observe.ts:825-845 vs :923-987. Right. | N2-N4 return actual plotted dataset; Q4 SQL/server math, never browser reduction; CLOSE-06. |

## Additional core findings

A29 — Corrected investigation, not a new lifecycle defect: the table comment describes checkpoints only, but status events are actively produced and explicitly required. Verified S/scribe_outbox.rs:645-695; S/verification/results.rs:458-478; architecture/bifrost-design.md:490-496. Preserve status-event queries; only fix their heuristic time bounds/ownership. Update the misleading table comment at its owner in CLOSE-02. No status-event removal or new behavior is authorized by this finding.

A30 — Viewer queries are elevated in Usage. Verified: S/components/usage/service.rs:238-240,269-275 resolves SystemReadAuthority for a viewer-triggered read. Q5 requires the viewer's grants. Keep the internal writer/projector principal, but run the report query through the requesting caller; refuse absent grants. Inspect retained storage's existing admin authorization separately, with no new meter or storage design. CLOSE-15; same one Bifrost data statement, changed caller. This is a permission-boundary correction, not a proposal to reopen Q5.

A31 — Telemetry subject labels cannot be filtered consistently. Verified: L/schemas.ts:247-250,315,322 omit subject_kind/name/version; B/traces/spans.rs:134-136, logs/records.rs and metrics/points.rs declare them. Add these existing column names to all three allowlists and facet choices; no public Card filter field. CLOSE-05/06; same statements.

A32 — Stale PR input JSON fields survive a table-based producer. Verified: L/schemas.ts:273-274 projects number/generation/head from inputs, while kept PR-REVIEWS source pins no longer store PR bookkeeping. Connect the generation table by frozen execution membership at the verification owner; never restore bookkeeping to input payloads. CLOSE-03; included P4 query, no per-row lookups.

A33 — RUM application selection also multiplexes page and pin. Verified: Q/rum.rs:144-175 returns selected flags on UNION branches. Replace with an ordinary bounded selector page and exact application read, separately authorized. CLOSE-12; application P budget becomes 2P when selector and selected app both load, not one packed P. Keep redacted application columns.

## Budget ledger

These are static source counts and proposed data-statement ceilings, excluding reusable session/permission/control statements. They are not measured latency or total HTTP claims. B means Bifrost statement, P means PostgreSQL data statement. Empty dependencies may issue fewer; no path issues more because there are more rows. The implementation records actual total HTTP, P control, P data, B and sequential waves at both sizes, including shared layouts. It must not call an unmeasured total zero. Authority: AGENTS.md, Reads have budgets; A2.

| Page/interaction | Core before, verified scope | Proposed after, full panel data budget |
|---|---|---|
| Overview | 5B plus ceil(identity filter bytes/4096) or ceil(identities/200) Card list pages; L/observe.ts:1405-1479 | 18B + 1P lookup: O1-O12 including expanded selector variants; two dependent waves, descriptions after O5. Fixed at 1/50 displayed rows. |
| Home | 3B (verification/activity/observed) + inventory's 2P + Service list 1P + optional label list 1P; R/+page.server.ts:46-65 | 7B + 4P: workload counts, activity scalar/timeline, observed scalar/timeline, attention selected-report query and attention grouping; inventory 2P, family page/count 2P. No result label lookup after verifier_ref salvage. |
| Service Overview | 1B verification + 3B telemetry; H/service-host.ts and H/overview.ts:312-383 | 11B: S1/S2, logs scalar, binding counts, attention, Gateway calls/costs/tokens scalar plus by-component cost/token reads; Card/detail/related pages remain separate fixed 1-page reads. |
| Model | 1B telemetry union + drift B chunks + optional labels; subject-host.ts:71-78 | 5B (M1-M3, D1 latest, D2 selected history), 1 bounded related/definition page when needed; exact Card and one versions page each. |
| Data | all reader pages + ceil(readers/50)B + optional label lookup | 2B (D1/D2) + 1P reader page; exact Card and versions each one bounded read. |
| Service Charts | 4 built-in/metric statements, plus each declared chart, potentially multiple dashboard executions; service-charts.ts:118-129 | 7 fixed B panels + at most 12 metric panels + at most 12 declared/saved panels per visible page, plus one metric-name page; configured pagination never requests all later pages. |
| Verify | list 1B + packed discovery 1B; observe.ts:1552-1652 | 13B: list, 10 mock facets, verdict and Verifier charts; output-dependent variants retain this count, bounded owner projection described below. Metadata lookups zero; viewer permission/control costs captured. |
| Execution/session members | base inspection and selected sections; adds min(member count,50) inspections; execution.ts:217-237 | one owner summary-page query for members; no N inspections. Inspector base/inputs/checkpoint/result/output/publications keep separate fixed section reads, at most 6B for the selected inspection; exact definition remains one independently authorized Card read. |
| PR | history 1B, optional pin 1B, member 1B | history 1B, current 1B, selected exact pin 0/1B, frozen-member page 1B, selected-member E0 1B: at most 5B, fixed for 1/50 displayed members and 10/10,000 retained generations. |
| Traces/Logs | packed stats P populations + 1 facets + list 1B; traces add counts 1B | 2 per stat (scalar/timeline) + 1 per facet + list 1B + traces counts 1B; configured stat/facet counts fixed. Trace waterfall 1B, detail 1B. |
| Metrics | scalar chart 1B or histogram 1B, labels 1B; browser adds summaries/distribution | at most 9B for four derived measures (p50/p95/mean/rate), four summaries and one distribution, plus labels 1B and raw list 1B, plus fixed facet queries; scalar metrics use only their displayed measure/summary; key-picker sample is one on-demand query, never per-series. |
| Gateway Overview | 1 packed B + deployment names P, gateway.ts:68-93 | 7B (G1-G7 including model cost/tokens), one bounded deployment-name P. |
| Gateway admin tabs | 1 packed P per view, Q/gateway.rs:246-399 | Deployments 2P; Controls 3P + 1B month-unpriced; Pricing 5P; open history adds 1P; existing memory catalog hit zero P, cold catalog lookup counted separately. |
| RUM Performance | 1 packed B, rum/sql.rs:107-151 | 4B (U1-U4), at most 2P for selector and selected application. Other explorer pages retain one query each. |
| Roles | 1P with per-role count subplan, roles.rs:58-70 | 2P (role page + grouped counts), plus shared shell counts; no count subplan per role. |
| People/Service accounts | page and counts; correlated role subplans | page 1P + assignments 1P + status count 1P; shell 2P compact totals; drawer account 1P + grants page 1P; key page independently authorized. |
| Settings GitHub/Gateway/Secrets | shared layouts and endpoint SQL totals are not established by static transport tests; STATE.md remaining scope | shared shell 2P; GitHub bounded connection/repository page at most 2P; Gateway tab budgets above; Secrets one bounded metadata page 1P. Capture whole-page actual totals before closing. |
| Analytics | listing 1P; opened asset/dependencies packed 1P; revisions/reference one unbounded P each | listing 1P; exact asset 1P plus dependency page 1P; revisions 1P per explicit page; references 1P per explicit page. |
| Repository registry | packed page/count 1P, lookup.rs:367-442 | page 1P + total 1P; definition/activity panels separately use existing Card read/E0. |
| Usage | 1B usage plus existing retained-storage snapshot reads and accounting freshness metadata | same 1B, delivery DISTINCT retained; same storage/freshness work, now viewer context. Fixed per configured source count, not object count; no redesign of retained storage. |
| Performance | one metrics batch, optional trace search; performance.ts:175-181 | unchanged metrics batch and at most one trace search; subsystem retained. |

Ceilings above are explicit proposed scopes, not claims every existing handler has that total today. Shared-layout/control counts must be measured through existing StatementCapture, not a new harness. Large result pages must return continuation or refuse; no partial data labeled complete. P10 is the explicit identity-only exception to time pruning, not a fabricated EXPLAIN result.

## Literal SQL and final code

Bifrost parameters are typed binds. Range predicates use inclusive start/exclusive end unless a selected report says through. Bound UID lists below show two placeholders; production supplies only the bounded visible page. This is a small placeholder expansion, not a SQL framework. Optional filters are appended only from the existing validated allowlist; no value is interpolated. PostgreSQL runs on TenantConn/RLS and retains server visibility restrictions before aggregation. VISIBLE below is an explicitly defined SQL predicate, not a database function: ($all OR card_uid = ANY($exact_uids::uuid[]) OR (kind,name) IN (SELECT * FROM unnest($family_kinds::text[],$family_names::text[]))). Bind it once at each registry owner, using existing push_visible. It is omitted only for an all-Card grant. Q/cards/lookup.rs:386-388; Q/cards/list.rs:64-66.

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



### V1 — Latest visible stable Service families

```sql
SELECT card_uid,kind,name,version,created_at,spec ->> 'description' AS description
FROM (SELECT DISTINCT ON (name) card_uid,kind,name,version,created_at,spec,version_major,version_minor,version_patch
      FROM wyrd.cards WHERE kind = 'Service' AND status NOT IN ('deleted','failed','expired') AND NOT version_is_prerelease
      ORDER BY name,version_major DESC,version_minor DESC,version_patch DESC,card_uid DESC) latest
ORDER BY created_at DESC,card_uid DESC LIMIT 13;
```

Insert existing push_visible before DISTINCT ON, never after LIMIT. The same live/stable/visible predicate supplies SELECT count(DISTINCT name) FROM wyrd.cards for the family scalar. For continuation apply the outer created_at/card_uid cursor. Index-only matching-range work is legitimate for exact counts; do not claim a count can read only 13 rows.

### V2 — One semantic version page

```sql
SELECT card_uid,kind,name,version,created_at
FROM wyrd.cards WHERE kind = $1 AND name = $2 AND status NOT IN ('deleted','failed','expired')
AND ($3::bytea IS NULL OR (version_precedence,card_uid) < ($3,$4::uuid))
ORDER BY version_precedence DESC,card_uid DESC LIMIT 51;
```

version_precedence is PROPOSED, not a core column. P1 approval is required. Add visibility before cursor. Key algorithm: encode numeric major/minor/patch as order-preserving unsigned fixed-width bytes; append 0x02 for stable or 0x01 for prerelease. Each prerelease identifier: numeric tag 0x01 + fixed-width digit-length + digits; nonnumeric tag 0x02 + ASCII bytes + NUL. End identifier-list with 0x00; ignore build metadata. Lexicographic byte ordering then implements numeric identifiers before text and shorter equal-prefix lists first. Registry writer derives this from the already validated version with one shared implementation; additive migration backfills all rows and prevents inconsistent writes. Use generated stored version_precedence bytea from proposed immutable wyrd.semver_precedence(version). This function is new migration-owned code, not an existing SQL function. Do not maintain independently mutable version/key values. Proposed index: (data_tenant_id,kind,name,version_precedence DESC,card_uid DESC), partial live predicate. Verify against semver crate comparisons, numeric prerelease 2/10, stable/prerelease, prefixes and metadata ties. No per-family prerelease scan.

### V3 — Strict semantic predecessor

```sql
SELECT card_uid,kind,name,version FROM wyrd.cards WHERE kind = $1 AND name = $2 AND status NOT IN ('deleted','failed','expired') AND version_precedence < $3::bytea ORDER BY version_precedence DESC,card_uid DESC LIMIT 1;
```

Same proposed key and visibility. Different builds at equal precedence are not predecessors. Default candidate cursor never crosses a scope/filter change.

### A1 — Verification count panel by workload_card_uid

```sql
SELECT workload_card_uid,count(*) FILTER (WHERE verdict = 'passed') AS passed,count(*) FILTER (WHERE verdict = 'failed') AS failed,count(*) FILTER (WHERE verdict = 'inconclusive') AS inconclusive,count(*) AS results,max(ended_at) AS latest FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND workload_card_uid IN ($3,$4) GROUP BY workload_card_uid ORDER BY workload_card_uid LIMIT 201;
```

These panels explicitly count produced result records, not execution outcomes. Where a panel is named executions or latest outcome, use E0 instead, selecting its checkpoint-chosen result; never silently change that denominator. Bind only the visible Service/subject page. A2/A3 Service variant adds workload_card_uid=$3 and the bounded declared subject/occurrence predicate.

### A2 — Verification count panel by subject_card_uid

```sql
SELECT subject_card_uid,count(*) FILTER (WHERE verdict = 'passed') AS passed,count(*) FILTER (WHERE verdict = 'failed') AS failed,count(*) FILTER (WHERE verdict = 'inconclusive') AS inconclusive,count(*) AS results,max(ended_at) AS latest FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND workload_card_uid IN ($3,$4) GROUP BY subject_card_uid ORDER BY subject_card_uid LIMIT 201;
```

These panels explicitly count produced result records, not execution outcomes. Where a panel is named executions or latest outcome, use E0 instead, selecting its checkpoint-chosen result; never silently change that denominator. Bind only the visible Service/subject page. A2/A3 Service variant adds workload_card_uid=$3 and the bounded declared subject/occurrence predicate.

### A3 — Verification count panel by binding_id,verifier_card_uid,subject_card_uid

```sql
SELECT binding_id,verifier_card_uid,subject_card_uid,count(*) FILTER (WHERE verdict = 'passed') AS passed,count(*) FILTER (WHERE verdict = 'failed') AS failed,count(*) FILTER (WHERE verdict = 'inconclusive') AS inconclusive,count(*) AS results,max(ended_at) AS latest FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND workload_card_uid IN ($3,$4) GROUP BY binding_id,verifier_card_uid,subject_card_uid ORDER BY binding_id,verifier_card_uid,subject_card_uid LIMIT 201;
```

These panels explicitly count produced result records, not execution outcomes. Where a panel is named executions or latest outcome, use E0 instead, selecting its checkpoint-chosen result; never silently change that denominator. Bind only the visible Service/subject page. A2/A3 Service variant adds workload_card_uid=$3 and the bounded declared subject/occurrence predicate.

### A4 — Home Service activity totals

```sql
SELECT workload_card_uid,count(*) AS requests,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND workload_card_uid IN ($3,$4) GROUP BY workload_card_uid ORDER BY workload_card_uid LIMIT 13;
```



### A5 — Home Service activity timeline

```sql
SELECT workload_card_uid,date_bin($5::interval,start_time_unix_nano) AS at,count(*) AS requests,count(*) FILTER (WHERE status_code = 2) AS errors FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND parent_span_id IS NULL AND workload_card_uid IN ($3,$4) GROUP BY workload_card_uid,at ORDER BY workload_card_uid,at LIMIT 2401;
```



### A6a — Home observed scalar

```sql
SELECT count(*) AS spans,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz;
```



### A6b — Home observed timeline

```sql
SELECT date_bin($3::interval,start_time_unix_nano) AS at,count(*) AS spans,count(*) FILTER (WHERE status_code = 2) AS errors FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz GROUP BY at ORDER BY at LIMIT 201;
```



### A7 — Home action details

```sql
WITH candidates AS (
 SELECT * FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND verdict = 'failed'
), chosen AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM candidates)
 GROUP BY execution_id
), selected_results AS (
 SELECT r.* FROM candidates r JOIN bifrost.verification.execution_inputs i ON i.execution_id = r.execution_id
 LEFT JOIN chosen c ON c.execution_id = r.execution_id WHERE NOT i.queue_execution OR r.result_id = c.result_id
)
SELECT r.result_id,r.execution_id,r.verifier_card_uid,r.verifier_ref,r.subject_kind,r.subject_name,r.subject_version,r.workload_card_uid,r.binding_id,r.ended_at,to_json(o.output) AS output
FROM selected_results r JOIN bifrost.verification.execution_outputs o ON o.result_id = r.result_id AND o.ended_at = r.ended_at WHERE o.ended_at >= $1::timestamptz AND o.ended_at < $2::timestamptz ORDER BY r.ended_at DESC,r.result_id DESC LIMIT 21;
```

verifier_ref is approved salvage and must land before this read. At the verification owner decode output.requirements once; name failed IDs and drift detail.features recorded scores/thresholds. Preserve outcome spellings from typed reports. Show 20 results and a continuation; do not invent absent scores. If action rows instead aggregate occurrences, group counts in a separate A1-style statement and use this detail page as examples, explicitly labeled; a capped detail page is not the exact count. The selected_results CTE already excludes orphan queued results.

### S1 — Declared components plus no component

```sql
SELECT subject_card_uid,count(*) AS spans,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND workload_card_uid = $3 AND (subject_card_uid IN ($4,$5) OR subject_card_uid IS NULL) GROUP BY subject_card_uid ORDER BY subject_card_uid NULLS LAST LIMIT 201;
```

One row per distinct declared exact component UID plus null; render declaration rows without telemetry as no records. Do not fold undeclared subjects into null. Page declared components if more than the bound; Service Signals S2 remains whole-Service. Alias rows referring to the same UID display that same component measurement without multiplying totals.

### S2 — Service Signals

```sql
SELECT count(*) AS spans,count(*) FILTER (WHERE status_code = 2) AS errors,count(*) FILTER (WHERE parent_span_id IS NULL) AS requests,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) FILTER (WHERE parent_span_id IS NULL) AS root_p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND workload_card_uid = $3;
```



### M1 — Model bifrost.traces.spans

```sql
SELECT count(*) AS records,count(*) FILTER (WHERE status_code = 2) AS errors,percentile_cont(0.95) WITHIN GROUP (ORDER BY CAST(duration_nano AS DOUBLE)) AS p95 FROM bifrost.traces.spans WHERE start_time_unix_nano >= $1::timestamptz AND start_time_unix_nano < $2::timestamptz AND subject_card_uid = $3;
```



### M2 — Model bifrost.logs.records

```sql
SELECT count(*) AS records FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND subject_card_uid = $3;
```



### M3 — Model bifrost.metrics.points

```sql
SELECT count(*) AS records FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND subject_card_uid = $3;
```



### D1 — Latest drift report per check

```sql
WITH candidates AS (
 SELECT * FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND verifier_card_uid IN ($3,$4)
), chosen AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $5::timestamptz AND occurred_at < $6::timestamptz AND execution_id IN (SELECT execution_id FROM candidates)
 GROUP BY execution_id
), selected_results AS (
 SELECT r.* FROM candidates r JOIN bifrost.verification.execution_inputs i ON i.execution_id = r.execution_id
 LEFT JOIN chosen c ON c.execution_id = r.execution_id WHERE NOT i.queue_execution OR r.result_id = c.result_id
)
SELECT r.verifier_card_uid,r.verifier_ref,r.binding_id,r.subject_card_uid,r.workload_card_uid,r.execution_id,r.result_id,r.ended_at,r.window_start,r.window_end,to_json(o.output) AS output
FROM (SELECT *,row_number() OVER (PARTITION BY verifier_card_uid,binding_id,subject_card_uid ORDER BY ended_at DESC,result_id DESC) AS place FROM selected_results) r
JOIN bifrost.verification.execution_outputs o ON o.result_id = r.result_id AND o.ended_at = r.ended_at WHERE r.place = 1 AND o.ended_at >= $1::timestamptz AND o.ended_at < $2::timestamptz
ORDER BY r.verifier_card_uid,r.binding_id,r.subject_card_uid LIMIT 201;
```

Feed only the bounded drift-Verifier page, identified from declared requirement kinds, never output text. Queued candidates are already restricted to their checkpoint-selected result before row_number. Model replaces Verifier set with subject_card_uid=$3 and pages drift bindings/check identities at the existing owner. Each immutable Verifier report includes its requirements; decode all typed drift requirements from the latest report. No busy check can evict another merely by having more history. If the check population exceeds the explicit page ceiling return continuation before claiming completeness.

### D2 — Selected drift requirement history

```sql
WITH candidates AS (
 SELECT * FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND verifier_card_uid = $3 AND binding_id = $4
), chosen AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $5::timestamptz AND occurred_at < $6::timestamptz AND execution_id IN (SELECT execution_id FROM candidates)
 GROUP BY execution_id
), selected_results AS (
 SELECT r.* FROM candidates r JOIN bifrost.verification.execution_inputs i ON i.execution_id = r.execution_id
 LEFT JOIN chosen c ON c.execution_id = r.execution_id WHERE NOT i.queue_execution OR r.result_id = c.result_id
)
SELECT r.verifier_card_uid,r.verifier_ref,r.binding_id,r.subject_card_uid,r.workload_card_uid,r.execution_id,r.result_id,r.ended_at,r.window_start,r.window_end,to_json(o.output) AS output FROM selected_results r JOIN bifrost.verification.execution_outputs o ON o.result_id = r.result_id AND o.ended_at = r.ended_at
WHERE o.ended_at >= $1::timestamptz AND o.ended_at < $2::timestamptz ORDER BY r.ended_at DESC,r.result_id DESC LIMIT 30;
```

Decode only the selected immutable requirement ID at the server. Scope standalone checks with binding_id IS NULL and exact subject instead of binding equality. Do not use JSON LIKE or CASE for feature × requirement positions. Preserve recorded ordering or reverse 30 rows for rendering; no recomputation of scores. The selected_results CTE already excludes orphan queued results.

### D3 — Raw drift samples

```sql
SELECT * FROM bifrost.drift.observations WHERE subject_card_uid = $3 AND created_at >= $1::timestamptz AND created_at < $2::timestamptz ORDER BY created_at DESC,record_id,series LIMIT 51;
```

Only for an explicit raw-evidence interaction under the drift owner; not the feature-score chart. created_at is the daily partition time; record_id and series are actual columns. Verified B/drift/observations.rs:25-43. The required UI chart reads D1/D2, not this optional raw inspection.

### E0 — Verification owner execution rows

```sql
WITH accepted AS (
 SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id
 FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz
), lifecycle AS (
 SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'status' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
), checkpoint AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'checkpoint' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
)
SELECT i.*,r.result_id,r.verdict,r.ended_at,
 CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status
FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id
LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id)
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz
```

This is one homogeneous lifecycle relation, not a packed panel program. $3 is the real retained-history start from existing retention metadata, $4 the fixed investigation cut; an unbounded-retention table has no fabricated start, so omit that lower predicate and record the approved P10 exception. Accepted range is independent of completion range. Checkpoints/results after the acceptance range remain eligible through the cut. queue_execution, not an assumed origin list, selects queued/direct semantics. verifier_ref is approved salvage. This server-owned derived relation is inlined per query; it is not a new physical table or database view. No SYSTEM authority. Each source uses current viewer grants and managed parent masking. Exact/group readers select bounded exact execution IDs instead of accepted range, with the same checkpoint-selection and lifecycle semantics.

### E1 — Verify metadata execution page

```sql
SELECT * FROM (WITH accepted AS (
 SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id
 FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz
), lifecycle AS (
 SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'status' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
), checkpoint AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'checkpoint' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
)
SELECT i.*,r.result_id,r.verdict,r.ended_at,
 CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status
FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id
LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id)
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) executions WHERE ($5::text IS NULL OR status = $5) AND ($6::text IS NULL OR verdict = $6) AND ($7::timestamptz IS NULL OR (recorded_at,execution_id) < ($7,$8)) ORDER BY recorded_at DESC,execution_id DESC LIMIT 51;
```

E0 means literal inlining of the immediately preceding SQL, not an executable table/function name. Use existing allowlisted scalar predicates for all selected fields before LIMIT. The P6 failed filter variant is described in E4; do not page first and filter afterward.

### E2 — Verify facet and verdict chart

```sql
SELECT status,count(*) AS executions FROM (WITH accepted AS (
 SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id
 FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz
), lifecycle AS (
 SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'status' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
), checkpoint AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'checkpoint' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
)
SELECT i.*,r.result_id,r.verdict,r.ended_at,
 CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status
FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id
LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id)
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) executions GROUP BY status ORDER BY executions DESC,status LIMIT 11;

SELECT date_bin($5::interval,recorded_at) AS at,verdict,count(*) AS executions FROM (WITH accepted AS (
 SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id
 FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz
), lifecycle AS (
 SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'status' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
), checkpoint AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'checkpoint' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
)
SELECT i.*,r.result_id,r.verdict,r.ended_at,
 CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status
FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id
LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id)
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) executions GROUP BY at,verdict ORDER BY at,verdict LIMIT 1001;
```

Each facet is a separate literal statement with one of status,verdict,verifier_card_uid,service_name,subject identity,run_id,group_id,Repository identity,PR identity,failed requirement. Apply the same filter population as the list, with conventional self-facet exclusion only if existing mock behavior calls for it. Repository = subject_kind Repository and origin pull_request, not a nonexistent repository column. Output-derived failed facet uses E4.

### E3 — Verify top-three Verifier timeline

```sql
WITH counts AS (SELECT verifier_card_uid,count(*) AS n FROM (WITH accepted AS (
 SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id
 FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz
), lifecycle AS (
 SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'status' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
), checkpoint AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'checkpoint' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
)
SELECT i.*,r.result_id,r.verdict,r.ended_at,
 CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status
FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id
LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id)
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) executions GROUP BY verifier_card_uid), leaders AS (SELECT verifier_card_uid FROM counts ORDER BY n DESC,verifier_card_uid LIMIT 3)
SELECT date_bin($5::interval,recorded_at) AS at,CASE WHEN verifier_card_uid IN (SELECT verifier_card_uid FROM leaders) THEN verifier_card_uid ELSE NULL END AS verifier,count(*) AS executions
FROM (WITH accepted AS (
 SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id
 FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz
), lifecycle AS (
 SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'status' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
), checkpoint AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'checkpoint' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
)
SELECT i.*,r.result_id,r.verdict,r.ended_at,
 CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status
FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id
LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id)
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) executions GROUP BY at,verifier ORDER BY at,verifier LIMIT 1001;
```

CASE chooses a series in this one mock-required chart, not different result shapes or panels. Server labels NULL as other and uses verifier_ref for leaders; actual UID/label cannot collide. A range with fewer than four Verifiers has no invented other series.

### E4 — Failed requirements and member summaries

```sql
SELECT e.*,to_json(o.output) AS output FROM (WITH accepted AS (
 SELECT execution_id,recorded_at,verifier_card_uid,verifier_ref,binding_id,group_id,origin,queue_execution,subject_kind,subject_name,subject_version,subject_card_uid,workload_card_uid,service_name,service_version,deployment_environment,run_id
 FROM bifrost.verification.execution_inputs WHERE recorded_at >= $1::timestamptz AND recorded_at < $2::timestamptz
), lifecycle AS (
 SELECT execution_id,last_value(status ORDER BY occurred_at,event_id) AS status
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'status' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
), checkpoint AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events
 WHERE occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND event = 'checkpoint' AND execution_id IN (SELECT execution_id FROM accepted)
 GROUP BY execution_id
)
SELECT i.*,r.result_id,r.verdict,r.ended_at,
 CASE WHEN i.queue_execution THEN coalesce(l.status,'pending') WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END AS status
FROM accepted i LEFT JOIN lifecycle l ON l.execution_id = i.execution_id LEFT JOIN checkpoint c ON c.execution_id = i.execution_id
LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND (NOT i.queue_execution OR r.result_id = c.result_id)
AND r.ended_at >= $3::timestamptz AND r.ended_at < $4::timestamptz) e LEFT JOIN bifrost.verification.execution_outputs o ON o.result_id = e.result_id AND o.ended_at = e.ended_at AND o.ended_at >= $3::timestamptz AND o.ended_at < $4::timestamptz ORDER BY e.recorded_at DESC,e.execution_id DESC LIMIT 100001;
```

Supported Variant functions do not establish typed array UNNEST. Proposed default under P6: bounded server streaming decode of typed requirements, filter before the returned 50-row page, aggregate facet/chart before returning; query 100001 and refuse the output-dependent panel if more than 100000 candidates, asking for a narrower range. Never report truncated totals. Cursor is over the filtered ordered rows, not raw output positions. The response and working memory stay bounded; no per-execution queries, new function or table. Missing fact for a pure SQL failed-array expression: proven Variant-array expansion in the pinned engine. Default is the existing server decoder, not fabricated SQL support. Member page uses E0 with 50 frozen/source IDs and LIMIT 51; no outputs unless the selected panel needs them. A new engine scalar function is an alternative requiring separate A6 approval, not authorized by these tasks.

### P1 — PR history

```sql
SELECT generation,observed_at,head_sha,title,full_name,admission_cause,repository_policy_ref,request_key,delivery_id,cardinality(frozen_members) AS member_count FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz AND ($6::timestamptz IS NULL OR observed_at < $6 OR (observed_at = $6 AND generation < $7)) ORDER BY observed_at DESC,generation DESC LIMIT 51;
```

Table/columns are approved PR-REVIEWS salvage, not present in core yet. Use provider identity and a visible investigation range. History continuation never changes current generation.

### P2 — PR current

```sql
SELECT generation,observed_at,head_sha,title,full_name,admission_cause,repository_policy_ref,request_key,delivery_id FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz ORDER BY observed_at DESC,generation DESC LIMIT 1;
```

Range covers retained history for the actual current read, not just the visible history page. Derive retained start from real policy; no epoch constant. If unbounded, record P10 exception and retain sorted-LIMIT early stop.

### P3 — Exact generation

```sql
SELECT generation,observed_at,head_sha,title,full_name,admission_cause,repository_policy_ref,request_key,delivery_id FROM bifrost.github.pull_request_reviews WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz AND generation = $6 LIMIT 1;
```

Timestamp-bearing links use observation day. Generation-only links query exact provider/generation across retention; no guessed observation range and no fallback to current if pin is missing.

### P4 — Frozen member page

```sql
SELECT position,member FROM (
SELECT unnest(generate_series(1,CAST(cardinality(frozen_members) AS BIGINT))) AS position,unnest(frozen_members) AS member
FROM bifrost.github.pull_request_reviews
WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND observed_at >= $4::timestamptz AND observed_at < $5::timestamptz AND generation = $6
) members WHERE position > coalesce($7,0) ORDER BY position LIMIT 51;
```

Preserve frozen binding order with the one-based position in the immutable member list. Position is an ephemeral page cursor, not a new stored column. Return frozen exact ref, admission disposition/refusal as typed columns. Pass only 50 IDs to E0. Typed parallel list expansion uses the same established generate_series/UNNEST form as L/observe.ts:832-841. No whole frozen-members array returned to UI. Identity-only pins retain P10 exception. P4 is also the execution-to-generation lookup source: use typed list membership at owner, exact execution ID and LIMIT 1, not inputs JSON.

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

### N1 — Gauge timeline and counter timeline

```sql
SELECT date_bin($4::interval,time_unix_nano) AS at,series_id,last_value(coalesce(CAST(int_value AS DOUBLE),double_value) ORDER BY time_unix_nano) AS value,last_value(coalesce(CAST(int_value AS VARCHAR),CAST(double_value AS VARCHAR)) ORDER BY time_unix_nano) AS text
FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'gauge'
GROUP BY at,series_id ORDER BY at,series_id LIMIT 10001;

WITH points AS (
 SELECT series_id,time_unix_nano AS t,start_time_unix_nano AS started,aggregation_temporality,is_monotonic,CAST(int_value AS DECIMAL(38,0)) AS i,double_value AS d
 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'sum'
), prior AS (
 SELECT *,lag(t) OVER series AS pt,lag(started) OVER series AS ps,lag(i) OVER series AS pi,lag(d) OVER series AS pd FROM points WINDOW series AS (PARTITION BY series_id ORDER BY t)
), increments AS (
 SELECT *,CASE WHEN aggregation_temporality = 1 THEN coalesce(CAST(i AS DOUBLE),d)
 WHEN pt IS NULL THEN CASE WHEN started >= $1::timestamptz THEN coalesce(CAST(i AS DOUBLE),d) ELSE 0 END
 WHEN started <> ps THEN coalesce(CAST(i AS DOUBLE),d)
 WHEN i IS NOT NULL AND pi IS NOT NULL THEN CAST(CASE WHEN i >= pi THEN i-pi ELSE i END AS DOUBLE)
 ELSE CASE WHEN coalesce(CAST(i AS DOUBLE),d) >= coalesce(CAST(pi AS DOUBLE),pd) THEN coalesce(CAST(i AS DOUBLE),d)-coalesce(CAST(pi AS DOUBLE),pd) ELSE coalesce(CAST(i AS DOUBLE),d) END END AS increase
 FROM prior WHERE is_monotonic OR aggregation_temporality = 1
)
SELECT date_bin($4::interval,t) AS at,series_id,sum(increase)/$5::double AS value FROM increments GROUP BY at,series_id ORDER BY at,series_id LIMIT 10001;
```

Separate statements for the selected metric kind, not both on every load. $5 is actual bucket duration in seconds. Retain existing mixed integer/double and reset semantics from metricQueries; exact integer subtraction occurs before conversion. Non-monotonic cumulative sums use last value per series/window, not rates. Group only compatible metric meaning/type/unit/temporality; explicit cross-series choice aggregates afterward at the server/SQL owner. Do not replace a gauge last-value rule with an average of samples. Reject excess series/rows or page identities first; never sum/fold arbitrary values in renderer.

### N2 — Explicit histogram bucket normalization

```sql
WITH points AS (
 SELECT time_unix_nano AS t,start_time_unix_nano AS started,series_id,aggregation_temporality,explicit_bounds AS bounds,bucket_counts AS counts,histogram_count AS n,histogram_sum AS total
 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'histogram'
), prior AS (
 SELECT *,lag(t) OVER series AS pt,lag(started) OVER series AS ps,lag(n) OVER series AS pn,lag(total) OVER series AS ptotal,lag(counts) OVER series AS pcounts,lag(bounds) OVER series AS pbounds
 FROM points WINDOW series AS (PARTITION BY series_id ORDER BY t)
), deltas AS (
 SELECT *,CASE WHEN aggregation_temporality = 2 AND pt IS NULL AND started < $1::timestamptz THEN false ELSE true END AS usable,
 CASE WHEN aggregation_temporality = 2 AND pt IS NOT NULL AND started = ps AND n >= pn AND bounds = pbounds THEN true ELSE false END AS subtract
 FROM prior
), expanded AS (
 SELECT date_bin($4::interval,t) AS at,series_id,bounds,unnest(generate_series(1,CAST(cardinality(counts) AS BIGINT))) AS bucket,unnest(counts) AS current_count,pcounts,subtract
 FROM deltas WHERE usable
)
SELECT at,series_id,bounds,bucket,sum(CAST(current_count AS DECIMAL(38,0))-CASE WHEN subtract THEN CAST(array_element(pcounts,bucket) AS DECIMAL(38,0)) ELSE 0 END) AS count
FROM expanded GROUP BY at,series_id,bounds,bucket ORDER BY at,series_id,bounds,bucket LIMIT 100001;
```

This is one domain normalization, no panel tags. First pre-range-start cumulative point is baseline; changed start/count reset or changed bounds starts a new distribution. Preserve current strict validation for impossible negative counts. Keep incompatible bounds separate. Native histogram/exponential/summary raw browsing remains intact. Exact quantiles cannot be reconstructed from summary quantiles as if they were raw samples. If requested derived native histogram math lacks engine support, use the existing server metrics owner; never send normalization rows to browser for math.

### N3 — Histogram quantile timeline

```sql
WITH buckets AS (WITH points AS (
 SELECT time_unix_nano AS t,start_time_unix_nano AS started,series_id,aggregation_temporality,explicit_bounds AS bounds,bucket_counts AS counts,histogram_count AS n,histogram_sum AS total
 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'histogram'
), prior AS (
 SELECT *,lag(t) OVER series AS pt,lag(started) OVER series AS ps,lag(n) OVER series AS pn,lag(total) OVER series AS ptotal,lag(counts) OVER series AS pcounts,lag(bounds) OVER series AS pbounds
 FROM points WINDOW series AS (PARTITION BY series_id ORDER BY t)
), deltas AS (
 SELECT *,CASE WHEN aggregation_temporality = 2 AND pt IS NULL AND started < $1::timestamptz THEN false ELSE true END AS usable,
 CASE WHEN aggregation_temporality = 2 AND pt IS NOT NULL AND started = ps AND n >= pn AND bounds = pbounds THEN true ELSE false END AS subtract
 FROM prior
), expanded AS (
 SELECT date_bin($4::interval,t) AS at,series_id,bounds,unnest(generate_series(1,CAST(cardinality(counts) AS BIGINT))) AS bucket,unnest(counts) AS current_count,pcounts,subtract
 FROM deltas WHERE usable
)
SELECT at,series_id,bounds,bucket,sum(CAST(current_count AS DECIMAL(38,0))-CASE WHEN subtract THEN CAST(array_element(pcounts,bucket) AS DECIMAL(38,0)) ELSE 0 END) AS count
FROM expanded GROUP BY at,series_id,bounds,bucket), ranked AS (
 SELECT *,sum(count) OVER (PARTITION BY at,series_id,bounds ORDER BY bucket) AS cumulative,sum(count) OVER (PARTITION BY at,series_id,bounds) AS total FROM buckets
), chosen AS (
 SELECT *,row_number() OVER (PARTITION BY at,series_id,bounds ORDER BY bucket) AS position FROM ranked WHERE cumulative >= $5::double * total AND count > 0
)
SELECT at,series_id,bounds,CASE WHEN bucket > cardinality(bounds) THEN array_element(bounds,cardinality(bounds))
 ELSE coalesce(array_element(bounds,bucket-1),least(0.0,array_element(bounds,1))) + (array_element(bounds,bucket)-coalesce(array_element(bounds,bucket-1),least(0.0,array_element(bounds,1)))) * ($5::double*total-(cumulative-count))/count END AS value,
 bucket > cardinality(bounds) AS at_least
FROM chosen WHERE position = 1 ORDER BY at,series_id LIMIT 10001;
```

The nested bucket relation is the literal N2 normalization, not a physical relation or UDF. Bind 0.50/0.95 for the selected chart. Quantiles are estimates from bucket interpolation, not exact raw-sample percentiles; keep the existing label and open-ended at_least flag. Output names exactly match plotted dataset. Zero total returns no quantile, not zero. The server may compute several requested quantiles in one homogeneous quantile-series result; that is one chart, not unrelated panel shapes.

### N4 — Histogram distribution and metric summary

```sql
SELECT series_id,bounds,bucket,sum(count) AS count FROM (WITH points AS (
 SELECT time_unix_nano AS t,start_time_unix_nano AS started,series_id,aggregation_temporality,explicit_bounds AS bounds,bucket_counts AS counts,histogram_count AS n,histogram_sum AS total
 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'histogram'
), prior AS (
 SELECT *,lag(t) OVER series AS pt,lag(started) OVER series AS ps,lag(n) OVER series AS pn,lag(total) OVER series AS ptotal,lag(counts) OVER series AS pcounts,lag(bounds) OVER series AS pbounds
 FROM points WINDOW series AS (PARTITION BY series_id ORDER BY t)
), deltas AS (
 SELECT *,CASE WHEN aggregation_temporality = 2 AND pt IS NULL AND started < $1::timestamptz THEN false ELSE true END AS usable,
 CASE WHEN aggregation_temporality = 2 AND pt IS NOT NULL AND started = ps AND n >= pn AND bounds = pbounds THEN true ELSE false END AS subtract
 FROM prior
), expanded AS (
 SELECT date_bin($4::interval,t) AS at,series_id,bounds,unnest(generate_series(1,CAST(cardinality(counts) AS BIGINT))) AS bucket,unnest(counts) AS current_count,pcounts,subtract
 FROM deltas WHERE usable
)
SELECT at,series_id,bounds,bucket,sum(CAST(current_count AS DECIMAL(38,0))-CASE WHEN subtract THEN CAST(array_element(pcounts,bucket) AS DECIMAL(38,0)) ELSE 0 END) AS count
FROM expanded GROUP BY at,series_id,bounds,bucket) normalized GROUP BY series_id,bounds,bucket ORDER BY series_id,bounds,bucket LIMIT 10001;

SELECT series_id,bounds,last_value(value ORDER BY at) AS latest,max(value) AS max,avg(value) AS mean FROM (WITH buckets AS (WITH points AS (
 SELECT time_unix_nano AS t,start_time_unix_nano AS started,series_id,aggregation_temporality,explicit_bounds AS bounds,bucket_counts AS counts,histogram_count AS n,histogram_sum AS total
 FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND metric_name = $3 AND metric_type = 'histogram'
), prior AS (
 SELECT *,lag(t) OVER series AS pt,lag(started) OVER series AS ps,lag(n) OVER series AS pn,lag(total) OVER series AS ptotal,lag(counts) OVER series AS pcounts,lag(bounds) OVER series AS pbounds
 FROM points WINDOW series AS (PARTITION BY series_id ORDER BY t)
), deltas AS (
 SELECT *,CASE WHEN aggregation_temporality = 2 AND pt IS NULL AND started < $1::timestamptz THEN false ELSE true END AS usable,
 CASE WHEN aggregation_temporality = 2 AND pt IS NOT NULL AND started = ps AND n >= pn AND bounds = pbounds THEN true ELSE false END AS subtract
 FROM prior
), expanded AS (
 SELECT date_bin($4::interval,t) AS at,series_id,bounds,unnest(generate_series(1,CAST(cardinality(counts) AS BIGINT))) AS bucket,unnest(counts) AS current_count,pcounts,subtract
 FROM deltas WHERE usable
)
SELECT at,series_id,bounds,bucket,sum(CAST(current_count AS DECIMAL(38,0))-CASE WHEN subtract THEN CAST(array_element(pcounts,bucket) AS DECIMAL(38,0)) ELSE 0 END) AS count
FROM expanded GROUP BY at,series_id,bounds,bucket), ranked AS (
 SELECT *,sum(count) OVER (PARTITION BY at,series_id,bounds ORDER BY bucket) AS cumulative,sum(count) OVER (PARTITION BY at,series_id,bounds) AS total FROM buckets
), chosen AS (
 SELECT *,row_number() OVER (PARTITION BY at,series_id,bounds ORDER BY bucket) AS position FROM ranked WHERE cumulative >= $5::double * total AND count > 0
)
SELECT at,series_id,bounds,CASE WHEN bucket > cardinality(bounds) THEN array_element(bounds,cardinality(bounds))
 ELSE coalesce(array_element(bounds,bucket-1),least(0.0,array_element(bounds,1))) + (array_element(bounds,bucket)-coalesce(array_element(bounds,bucket-1),least(0.0,array_element(bounds,1)))) * ($5::double*total-(cumulative-count))/count END AS value,
 bucket > cardinality(bounds) AS at_least
FROM chosen WHERE position = 1) plotted GROUP BY series_id,bounds ORDER BY series_id,bounds LIMIT 51;
```

Each statement is independent. Normalization inlines only the selected domain query. Summary computes from complete plotted windows, never repeated on every row then deduplicated. Mean uses known elapsed/count semantics for the displayed measure; histogram mean is sum(delta histogram_sum)/sum(delta histogram_count), null unless every sum exists. Apply the same reset rules as N2 in a separate scalar query if the mean panel is displayed. Preserve decimal text where existing summary contract promises integer exactness. Browser only renders values/labels; SQL or server returns final numbers. Test reset, first baseline, mixed numeric types, missing sum, changed bounds, empty/open bucket and overflow boundaries at the existing owner.

### C1 — Custom metric identity page

```sql
SELECT metric_name,metric_type,unit,aggregation_temporality,is_monotonic FROM bifrost.metrics.points WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND (workload_card_uid = $3 OR subject_card_uid IN ($4,$5)) GROUP BY metric_name,metric_type,unit,aggregation_temporality,is_monotonic ORDER BY metric_name,metric_type,unit,aggregation_temporality,is_monotonic LIMIT 13;
```

Display 12 and a cursor using the complete identity tuple, handling NULL explicitly. Every built-in, metric and authored Service chart retains the approved union population: workload = exact Service OR subject in declared exact components. Use existing analytics execution scope enforcement, not a browser filter. Service verification chart groups ended_at/verdict; drift uses D2; spans/logs use separate T5 analogues. Tokens and cost use G6/G5 with that same scope. Authored queries remain authored SQL, not rewritten into panel packing.

### G1 — Gateway totals

```sql
SELECT count(*) AS requests,count(*) FILTER (WHERE outcome <> 'succeeded' AND NOT refused) AS failed,count(*) FILTER (WHERE refused) AS refused FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3);
```

FAILED is outcome <> 'succeeded' AND NOT refused; UNPRICED is cost IS NULL AND NOT refused AND (outcome = 'succeeded' OR usage IS NOT NULL). Verified H/gateway.ts:31-41. The audit's outcome = 'failed' narrows failures incorrectly. Calls are counted before expanding usage. An outcome refused must not also be subtracted as failed from succeeded.

### G2 — Gateway request timeline

```sql
SELECT date_bin($4::interval,started_at) AS at,outcome,refused,count(*) AS requests FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3) GROUP BY at,outcome,refused ORDER BY at,outcome,refused LIMIT 2001;
```



### G3 — Gateway latency

```sql
SELECT date_bin($4::interval,started_at) AS at,percentile_cont(0.5) WITHIN GROUP (ORDER BY date_part('epoch',terminal_at)-date_part('epoch',started_at)) AS p50,percentile_cont(0.95) WITHIN GROUP (ORDER BY date_part('epoch',terminal_at)-date_part('epoch',started_at)) AS p95 FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3) GROUP BY at ORDER BY at LIMIT 201;
```



### G4 — Gateway model rows

```sql
SELECT requested_deployment,requested_model['model'] AS model,count(*) AS requests,count(*) FILTER (WHERE outcome <> 'succeeded' AND NOT refused) AS failed,count(*) FILTER (WHERE refused) AS refused,percentile_cont(0.95) WITHIN GROUP (ORDER BY date_part('epoch',terminal_at)-date_part('epoch',started_at)) AS p95 FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3) GROUP BY requested_deployment,requested_model['model'] ORDER BY requests DESC,requested_deployment,model LIMIT 201;
```



### G5 — Costs by currency

```sql
SELECT currency,CAST(sum(CAST(cost AS DECIMAL(38,12))) AS VARCHAR) AS amount FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3) AND cost IS NOT NULL GROUP BY currency ORDER BY currency LIMIT 101;
```

For Service scalar use workload_card_uid=$3, for Service Charts enforce union population. Do not CAST money to DOUBLE or combine currencies. Service per-component costs add subject_card_uid group and bounded declared/null predicate.

### G6 — Token quantities by model/dimension

```sql
SELECT requested_deployment,model,u['dimension'] AS dimension,CAST(sum(CAST(u['quantity'] AS DECIMAL(38,12))) AS VARCHAR) AS tokens FROM (SELECT requested_deployment,requested_model['model'] AS model,unnest(usage) AS u FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3)) used WHERE u['unit'] = 'tokens' GROUP BY requested_deployment,model,u['dimension'] ORDER BY requested_deployment,model,dimension LIMIT 2001;
```

A token timeline adds date_bin(started_at) to this one panel query instead of model if that chart is displayed. Service by-component variant selects/groups subject_card_uid; scalar variant omits model groups. UNNEST usage alone: no NULL marker and no call-cost aggregate on expanded rows.

### G7 — Model cost rows

```sql
SELECT requested_deployment,requested_model['model'] AS model,currency,CAST(sum(CAST(cost AS DECIMAL(38,12))) AS VARCHAR) AS amount FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND ($3::text IS NULL OR requested_deployment = $3) AND cost IS NOT NULL GROUP BY requested_deployment,requested_model['model'],currency ORDER BY requested_deployment,model,currency LIMIT 2001;
```

Join already aggregated model/currency rows for presentation; they are not a complete pricing catalog. The month-unpriced card keeps its own existing scalar aggregate, independent of deployment filter when its contract says tenant-month.

### J1 — Gateway deployments and policy

```sql
SELECT d.name,d.deployment,c.state AS credential_state FROM wyrd.gateway_provider_deployments d LEFT JOIN wyrd.gateway_provider_credentials c ON c.data_tenant_id = d.data_tenant_id AND c.name = d.credential_name AND c.provider = d.credential_provider WHERE d.name > coalesce($1,'') ORDER BY d.name LIMIT $2;

SELECT fallback,governance,capture FROM wyrd.gateway_policies;
```

Actual tables/columns verified migration 20260924000000_gateway_administration.sql:18-128. TenantConn/RLS, viewer gateway:read. Compose typed sections in Rust. Do not affect admission snapshots/caches. Controls adds bounded deployments/models and existing active-currency read as separate query.

### J2 — Pricing model page

```sql
SELECT models.deployment,models.model,d.deployment AS stored FROM (
 SELECT deployment,model FROM wyrd.gateway_model_pricing GROUP BY deployment,model
 UNION SELECT d.name AS deployment,m.model FROM wyrd.gateway_provider_deployments d CROSS JOIN LATERAL jsonb_array_elements_text(coalesce(d.deployment->'models','[]'::jsonb)) AS m(model)
) models LEFT JOIN wyrd.gateway_provider_deployments d ON d.name = models.deployment WHERE (models.deployment,models.model) > (coalesce($1,''),coalesce($2,'')) ORDER BY models.deployment,models.model LIMIT $3;
```

This is a homogeneous identity collection; UNION expresses model membership, not panel tags. Read in-force tenant versions for this bounded identity page with one set query J3. Catalog fallback remains existing memory owner. No recursive per-model family walk.

### J3 — In-force pricing page

```sql
SELECT DISTINCT ON (deployment,model) deployment,model,entry,active,effective_at FROM wyrd.gateway_model_pricing WHERE active AND effective_at <= $3::timestamptz AND (deployment,model) IN (SELECT * FROM unnest($1::text[],$2::text[])) ORDER BY deployment,model,effective_at DESC;
```

Use J10 for the existing any-active override flag; never use LIMIT 1 across all models. Preserve immutable version writes and future effective times. gateway_model_pricing_active_idx is existing; migration 20261125005100_gateway_active_pricing.sql:8. Exactly one row per visible model, not per-row SQL.

### J4 — Selected price history

```sql
SELECT entry,active,effective_at,version FROM wyrd.gateway_model_pricing WHERE deployment = $1 AND model = $2 AND ($3::timestamptz IS NULL OR effective_at < $3) ORDER BY effective_at DESC LIMIT 51;
```

Verified migration 20260924000000_gateway_administration.sql:127 has UNIQUE(data_tenant_id,deployment,model,effective_at). Effective time alone is therefore a complete cursor within one model; do not add tie machinery for an unreachable state. Read one selected model, never an optional nested history envelope.

### J5 — Role page and grouped member counts

```sql
SELECT id,name,permissions,description FROM wyrd.auth_roles WHERE ($1::text IS NULL OR name > $1) ORDER BY name LIMIT 51;

SELECT b.role_id,count(DISTINCT coalesce(b.user_id,b.service_account_id,m.user_id,m.service_account_id)) AS members
FROM wyrd.auth_role_bindings b LEFT JOIN wyrd.auth_group_memberships m ON m.data_tenant_id = b.data_tenant_id AND m.group_id = b.group_id
WHERE b.role_id = ANY($1::uuid[]) AND coalesce(b.user_id,b.service_account_id,m.user_id,m.service_account_id) IN (
 SELECT id FROM wyrd.auth_users WHERE status <> 'deleted' UNION ALL SELECT id FROM wyrd.auth_service_accounts WHERE principal_kind = 'service' AND status <> 'deleted')
GROUP BY b.role_id ORDER BY b.role_id;
```

Preserve assignable-principal eligibility and distinct holders across direct and group bindings. Set missing returned counts to zero only after successful count read. Tenant admin/system are excluded by existing principal universe, not counted merely because they have a binding. Source role_holders in Q/auth/roles.rs:17-30 and assignable_principals_union at principal_directory.rs:20-40.

### J6 — Principal page assignments

```sql
SELECT p.id,p.kind,p.status,p.email,p.name,p.display_name FROM (
 SELECT id,'user'::text AS kind,status,email,username AS name,display_name FROM wyrd.auth_users WHERE status <> 'deleted'
 UNION ALL SELECT id,'service'::text,status,NULL::text,name,NULL::text FROM wyrd.auth_service_accounts WHERE principal_kind = 'service' AND status <> 'deleted') p
WHERE ($1::uuid IS NULL OR p.id > $1) ORDER BY p.id LIMIT 51;

SELECT coalesce(b.user_id,b.service_account_id,m.user_id,m.service_account_id) AS principal_id,r.name,b.scope
FROM wyrd.auth_role_bindings b JOIN wyrd.auth_roles r ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id
LEFT JOIN wyrd.auth_group_memberships m ON m.data_tenant_id = b.data_tenant_id AND m.group_id = b.group_id
WHERE coalesce(b.user_id,b.service_account_id,m.user_id,m.service_account_id) = ANY($1::uuid[])
GROUP BY principal_id,r.name,b.scope ORDER BY principal_id,r.name,b.scope;
```

Add existing kind/email/name/role filters before page LIMIT. Read issuer labels in one bounded set over displayed user IDs, not correlated subqueries. If assignments exceed the response budget, show bounded role labels and explicit drawer continuation, never fetch all grants silently. J6 is not a proposal to drop identity_issuer or workload restriction columns from existing response: append those actual scalar fields from the base tables and batch identity read. Retain existing status counts, not count(page).

### J7 — Account grant page

```sql
SELECT b.id,b.role_id,b.scope,b.group_id,r.name AS role,g.name AS group_name FROM wyrd.auth_role_bindings b JOIN wyrd.auth_roles r ON r.data_tenant_id = b.data_tenant_id AND r.id = b.role_id LEFT JOIN wyrd.auth_groups g ON g.data_tenant_id = b.data_tenant_id AND g.id = b.group_id
WHERE (b.user_id = $1 OR b.service_account_id = $1 OR b.group_id IN (SELECT group_id FROM wyrd.auth_group_memberships WHERE user_id = $1 OR service_account_id = $1)) AND ($2::uuid IS NULL OR b.id > $2)
ORDER BY b.id LIMIT 51;
```

Read exact account separately. Page grants before rendering; expose direct versus inherited group source and restrict grant mutations as before. Key listing remains independently authorized and paged. No all-grants JSON envelope.

### U1 — RUM vitals

```sql
SELECT name,percentile_cont(0.75) WITHIN GROUP (ORDER BY latest) AS p75,count(*) AS views FROM (SELECT view_id,name,last_value(value ORDER BY client_time,sequence) AS latest FROM bifrost.rum.events WHERE application_id = $1 AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz AND kind = 'vital' GROUP BY view_id,name) latest_vitals GROUP BY name ORDER BY name LIMIT 11;
```

Latest-per-view is domain semantics, not duplicate concealment. Keep view identity/application scope and exact vital set. Do not count every report as a separate user view.

### U2 — RUM resources

```sql
SELECT name,method,count(*) AS requests,count(*) FILTER (WHERE outcome <> 'ok' OR status_code >= 500) AS failures,percentile_cont(0.75) WITHIN GROUP (ORDER BY duration_ms) AS p75 FROM bifrost.rum.events WHERE application_id = $1 AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz AND kind = 'resource' GROUP BY name,method ORDER BY p75 DESC,name,method LIMIT 101;
```



### U3 — RUM support

```sql
SELECT count(*) AS views,count(*) FILTER (WHERE vital_support LIKE '%LCP%') AS lcp,count(*) FILTER (WHERE vital_support LIKE '%INP%') AS inp,count(*) FILTER (WHERE vital_support LIKE '%CLS%') AS cls FROM bifrost.rum.events WHERE application_id = $1 AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz AND kind = 'view';
```

These are explicit persisted support labels, unlike substring-searching arbitrary judgment JSON. Retain missing/unsupported state separately from zero measurements.

### U4 — RUM sampling

```sql
SELECT sample_rate,count(*) AS views FROM bifrost.rum.events WHERE application_id = $1 AND ingested_at >= $2::timestamptz AND ingested_at < $3::timestamptz AND kind = 'view' GROUP BY sample_rate ORDER BY sample_rate LIMIT 101;
```

Keep the existing configured MAX_SAMPLE_RATES/oversize behavior rather than silently truncate. Other Sessions/Error/detail SQL stays at current owner with bounded IDs/ranges. Table columns/time layout: B/rum/events.rs:37-84.

### Y1 — Exact asset and dependencies

```sql
SELECT a.id,a.kind,a.current_revision,a.service_family,a.maintainer,r.revision,r.title,r.description,r.definition FROM wyrd.analytics_assets a JOIN wyrd.analytics_asset_revisions r ON r.data_tenant_id = a.data_tenant_id AND r.asset_id = a.id AND r.revision = coalesce($2,a.current_revision) WHERE a.id = $1;

SELECT x.target_id,x.target_revision,p.title,p.description,p.definition FROM wyrd.analytics_asset_references x JOIN wyrd.analytics_asset_revisions p ON p.data_tenant_id = x.data_tenant_id AND p.asset_id = x.target_id AND p.revision = x.target_revision WHERE x.asset_id = $1 AND x.revision = $2 AND ($3::uuid IS NULL OR x.target_id > $3) ORDER BY x.target_id,x.target_revision LIMIT 51;
```

Reuse ASSET_AT_SQL/PINS_SQL typed mapping and per-source authorization; this sketch narrows displayed columns but does not remove response fields. If a chart execution needs every declared dependency, respect its existing explicit definition bound and batch exact pins; pagination is for displayed dependency collections, never execute a partial dashboard as complete. No opened discriminator.

### Y2 — Asset revision page

```sql
SELECT revision,title,description,definition,created_by,created_at FROM wyrd.analytics_asset_revisions WHERE asset_id = $1 AND ($2::integer IS NULL OR revision < $2) ORDER BY revision DESC LIMIT 51;
```



### Y3 — Referencing asset page

```sql
SELECT a.id,a.kind,a.current_revision,a.updated_at,r.title,x.target_revision FROM wyrd.analytics_assets a JOIN wyrd.analytics_asset_revisions r ON r.data_tenant_id = a.data_tenant_id AND r.asset_id = a.id AND r.revision = a.current_revision JOIN wyrd.analytics_asset_references x ON x.data_tenant_id = a.data_tenant_id AND x.asset_id = a.id AND x.revision = a.current_revision WHERE x.target_id = $1 AND ($2::timestamptz IS NULL OR (a.updated_at,a.id) < ($2,$3::uuid)) ORDER BY a.updated_at DESC,a.id DESC LIMIT 51;
```

Retain viewer asset visibility before LIMIT; referenced asset IDs do not grant source query authority. Actual schema: migration 20261125003000_analytics_assets.sql:12-83.

### K1 — Repository page owner

```sql
WITH visible_cards AS (
 SELECT card_uid,name,version,spec,selected_at,version_precedence FROM wyrd.cards
 WHERE kind = 'Repository' AND status <> 'deleted'
 AND ($1::boolean OR card_uid = ANY($2::uuid[]) OR name = ANY($3::text[]))
), reach AS (
 SELECT r->>'repository_id' AS repository_id,min(r->>'full_name') AS full_name
 FROM wyrd.github_installations g,jsonb_array_elements(g.repositories) r GROUP BY r->>'repository_id'
), families AS (
 SELECT name,count(*) AS versions FROM visible_cards GROUP BY name
), newest AS (
 SELECT DISTINCT ON (name) name,version,spec FROM visible_cards ORDER BY name,version_precedence DESC,card_uid DESC
), selected AS (
 SELECT name,version,spec FROM visible_cards WHERE selected_at IS NOT NULL
), declared AS (
 SELECT f.name,f.versions,n.spec->>'repository_id' AS repository_id,coalesce(s.version,n.version) AS opens,s.version AS selected_version,coalesce(jsonb_array_length(s.spec->'verified_by'),0) AS bindings
 FROM families f JOIN newest n USING(name) LEFT JOIN selected s USING(name)
), repositories AS (
 SELECT d.name IS NULL AS undeclared,coalesce(d.name,r.full_name,r.repository_id) AS sort_key,d.name,coalesce(d.repository_id,r.repository_id) AS repository_id,r.full_name,coalesce(d.versions,0) AS versions,d.opens,d.selected_version,coalesce(d.bindings,0) AS bindings,
 CASE WHEN d.name IS NULL THEN 'undeclared' WHEN d.selected_version IS NULL THEN 'unselected' WHEN r.full_name IS NULL THEN 'inactive' WHEN d.bindings = 0 THEN 'none' ELSE 'ready' END AS readiness
 FROM declared d FULL OUTER JOIN reach r ON r.repository_id = d.repository_id
), filtered AS (
 SELECT * FROM repositories WHERE (NOT undeclared OR $4::boolean)
 AND ($5::text IS NULL OR strpos(lower(coalesce(name,'') || ' ' || coalesce(full_name,'')),lower($5)) > 0)
 AND ($6::text[] IS NULL OR readiness = ANY($6))
)
SELECT * FROM filtered WHERE ($7::boolean IS NULL OR (undeclared,sort_key) > ($7,$8::text)) ORDER BY undeclared,sort_key LIMIT 51;
```

The result is one homogeneous Repository collection, including reachable undeclared entries as the existing contract requires. undeclared and readiness are real business fields; no code splits tagged result shapes. Viewer visibility is applied before family/version selection. $1 is the all-Repository grant, $2 exact readable UIDs, $3 readable family names; $4 is permitted undeclared discovery. Retain existing independent GitHub connection authority before exposing reach. version_precedence is the approved P1 generated key, not an existing core column. selected_at is declared by migration 20261111000002_repository_cards.sql; versions/readiness/reach fields match Q/cards/lookup.rs:372-412. No arrays of all versions, recursive family walk or empty sentinel row.

### K2 — Repository total

```sql
WITH visible_cards AS (
 SELECT card_uid,name,version,spec,selected_at,version_precedence FROM wyrd.cards
 WHERE kind = 'Repository' AND status <> 'deleted'
 AND ($1::boolean OR card_uid = ANY($2::uuid[]) OR name = ANY($3::text[]))
), reach AS (
 SELECT r->>'repository_id' AS repository_id,min(r->>'full_name') AS full_name
 FROM wyrd.github_installations g,jsonb_array_elements(g.repositories) r GROUP BY r->>'repository_id'
), families AS (
 SELECT name,count(*) AS versions FROM visible_cards GROUP BY name
), newest AS (
 SELECT DISTINCT ON (name) name,version,spec FROM visible_cards ORDER BY name,version_precedence DESC,card_uid DESC
), selected AS (
 SELECT name,version,spec FROM visible_cards WHERE selected_at IS NOT NULL
), declared AS (
 SELECT f.name,f.versions,n.spec->>'repository_id' AS repository_id,coalesce(s.version,n.version) AS opens,s.version AS selected_version,coalesce(jsonb_array_length(s.spec->'verified_by'),0) AS bindings
 FROM families f JOIN newest n USING(name) LEFT JOIN selected s USING(name)
), repositories AS (
 SELECT d.name IS NULL AS undeclared,coalesce(d.name,r.full_name,r.repository_id) AS sort_key,d.name,coalesce(d.repository_id,r.repository_id) AS repository_id,r.full_name,coalesce(d.versions,0) AS versions,d.opens,d.selected_version,coalesce(d.bindings,0) AS bindings,
 CASE WHEN d.name IS NULL THEN 'undeclared' WHEN d.selected_version IS NULL THEN 'unselected' WHEN r.full_name IS NULL THEN 'inactive' WHEN d.bindings = 0 THEN 'none' ELSE 'ready' END AS readiness
 FROM declared d FULL OUTER JOIN reach r ON r.repository_id = d.repository_id
), filtered AS (
 SELECT * FROM repositories WHERE (NOT undeclared OR $4::boolean)
 AND ($5::text IS NULL OR strpos(lower(coalesce(name,'') || ' ' || coalesce(full_name,'')),lower($5)) > 0)
 AND ($6::text[] IS NULL OR readiness = ANY($6))
)
SELECT count(*) AS total FROM filtered;
```

Same filters/visibility as K1, independent of cursor. Exact count over its matching index ranges; no synthetic empty page row. One collection plus one scalar is 2P.

### Z1 — Usage delivery accounting

```sql
SELECT date_trunc('hour',hour_start) AS bucket,source,sum(bytes_delta) AS bytes,sum(rows_delta) AS row_count,sum(object_count_delta) AS objects
FROM (SELECT DISTINCT delivery_id,hour_start,source,bytes_delta,rows_delta,object_count_delta FROM bifrost.system.usage_hourly WHERE meter_version = 1 AND hour_start >= $1::timestamptz AND hour_start < $2::timestamptz) delivered
GROUP BY bucket,source ORDER BY bucket,source;
```

Daily view changes only date_trunc unit to day. Meter version 1 is current wyrd-spec/src/usage.rs:22; bind the owner constant rather than copy a magic value into the UI. Source has exactly eight approved enum values. Keep server-owned retained physical storage and projection/backlog/provisional metadata unchanged. Run report query as viewer; internal writer remains internal. No span-identity dedup.

### Z2 — Performance qualifier final code

```sql
-- No SQL replacement: keep TRACE_SUBSYSTEM and the existing registered-operation trace search.
```

Code: overview -> undefined, memory -> null, verification -> verification, bifrost -> bifrost, gateway -> gateway. Keep S/components/platform/telemetry/traces.rs:590-613; a matching child qualifies its HTTP-rooted diagnostic trace. Metrics remain one batched HTTP query per load under the existing platform authority. No root-service rule is applied to this private diagnostics subsystem.

## Renderer final code

Replace L/plot.ts:43-75 with the existing recordedSeries grouping at :90-103, retaining point values and server order. For each row: find/create line by typed identity; append {x: parsed timestamp, y: numeric value}; return lines. No add, rank, sort, tail fold or percentile reducer. Empty values remain gaps. Keep formatting and typed captions. Open in Query receives the exact producing statement and binds, including normalization/quantile SQL where applicable. Every chart-specific top/other rule lives in its own query, not the generic renderer. Owners: CLOSE-05 and CLOSE-06.

## Storage-specific verification contract

Every changed panel: two displayed populations (1 and 50, or the table's small/large retained fixtures) through the actual HTTP/UI owner, exact expected figures/order/cursors, denied grant and foreign parent/tenant cases. StatementCapture pins data and control counts separately and detects per-row calls. Bifrost EXPLAIN/EXPLAIN ANALYZE on multi-day published plus live data shows its actual time partition and stamped-dimension/Bloom file pruning; approved identity-only exceptions demonstrate identity/file pruning without falsely claiming time pruning. PostgreSQL EXPLAIN uses the applicable existing/proposed identity, latest, primary, listing or binding index; aggregate matching-range scans are distinguished from unrelated full-table work. Do not require Bifrost to have no sort. No performance benchmark or new harness. Record evidence on the actual final candidate; prior branch PASS records are not substitutes. Authority: design/closeout.md, A2-A4; AGENTS.md, Testing; current hard limit prohibits executing these checks today.

### S3 — Service error logs

```sql
SELECT count(*) AS logs,count(*) FILTER (WHERE severity_number >= 17) AS errors FROM bifrost.logs.records WHERE time_unix_nano >= $1::timestamptz AND time_unix_nano < $2::timestamptz AND workload_card_uid = $3;
```

Absent source/denial is distinct from a successful zero. Source columns verified B/logs/records.rs.

### S4 — Service binding verdict counts

```sql
SELECT binding_id,verifier_card_uid,subject_card_uid,count(*) FILTER (WHERE verdict = 'passed') AS passed,count(*) FILTER (WHERE verdict = 'failed') AS failed,count(*) AS results,max(ended_at) AS latest FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND workload_card_uid = $3 GROUP BY binding_id,verifier_card_uid,subject_card_uid ORDER BY binding_id,verifier_card_uid,subject_card_uid LIMIT 201;
```

Use the bounded binding occurrence page. Latest execution verdict instead uses E0; do not infer it from these counts.

### A8 — Home action count

```sql
WITH candidates AS (
 SELECT * FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz AND verdict = 'failed'
), chosen AS (
 SELECT execution_id,last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence) AS result_id
 FROM bifrost.verification.execution_events WHERE event = 'checkpoint' AND occurred_at >= $3::timestamptz AND occurred_at < $4::timestamptz AND execution_id IN (SELECT execution_id FROM candidates)
 GROUP BY execution_id
), selected_results AS (
 SELECT r.* FROM candidates r JOIN bifrost.verification.execution_inputs i ON i.execution_id = r.execution_id
 LEFT JOIN chosen c ON c.execution_id = r.execution_id WHERE NOT i.queue_execution OR r.result_id = c.result_id
)
SELECT count(*) AS action_groups FROM (SELECT verifier_card_uid,subject_card_uid,workload_card_uid FROM selected_results GROUP BY verifier_card_uid,subject_card_uid,workload_card_uid) failures;
```

Exact count, not the length of A7. This uses the same selected failing-result population as A7; its count is independent of the displayed detail cap.

### U5a — RUM selector page

```sql
SELECT name,service_name FROM wyrd.rum_applications WHERE name > coalesce($1,'') AND ($2::text[] IS NULL OR service_name = ANY($2)) ORDER BY name LIMIT 51;
```

Retain all existing application_columns scalar fields/redacted response mapping; the two displayed columns here are verified Q/rum.rs:155-175. TenantConn plus existing family visibility, no selected flag.

### U5b — RUM selected application

```sql
SELECT * FROM wyrd.rum_applications WHERE name = $1;
```

Reuse rum_application at Q/rum.rs:129-140 and separately authorize the selected application. Never use selector visibility as authorization for an exact read.

### J8 — Compact settings counts

```sql
SELECT count(*) FILTER (WHERE kind = 'user' AND status = 'active') AS users_active,
count(*) FILTER (WHERE kind = 'user' AND status = 'suspended') AS users_suspended,
count(*) FILTER (WHERE kind = 'service' AND status = 'active') AS services_active,
count(*) FILTER (WHERE kind = 'service' AND status = 'suspended') AS services_suspended
FROM (SELECT 'user' AS kind,status FROM wyrd.auth_users WHERE status <> 'deleted'
UNION ALL SELECT 'service' AS kind,status FROM wyrd.auth_service_accounts WHERE principal_kind = 'service' AND status <> 'deleted') principals;

SELECT count(*) AS roles FROM wyrd.auth_roles;
```

Two plain scalar sections. The union is one homogeneous principal universe, not result tags. Existing compact-summary source: PRINCIPALS Q/auth/principal_directory.rs:161-175. Use TenantConn and source admin permission.

### J9 — Redacted issuer page

```sql
SELECT issuer_url,jwks_uri,expected_audience,client_id,client_auth,claim_mapping,group_role_map,default_roles,principal_kind,jwks_ttl_secs FROM wyrd.auth_trusted_issuers WHERE ($1::text IS NULL OR issuer_url > $1) AND client_auth IN ('SecretBasic','SecretPost') ORDER BY issuer_url LIMIT 51;
```

Secret-only version shown; all-issuer page omits that one predicate. Do not select sealed secrets. Branch source: PRINCIPALS Q/auth/trusted_issuers.rs:22-48. Retain existing operator page view_columns projection and connection_id cursor; no SQL secret loading.

### S5-total — Service Gateway call counts total

```sql
SELECT count(*) AS calls FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3;
```

No usage expansion on call counts.

### S6-total — Service Gateway costs total

```sql
SELECT currency,CAST(sum(CAST(cost AS DECIMAL(38,12))) AS VARCHAR) AS amount FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3 AND cost IS NOT NULL GROUP BY currency ORDER BY currency LIMIT 201;
```

Currencies separate; no float reduction.

### S7-total — Service Gateway tokens total

```sql
SELECT CAST(sum(CAST(u['quantity'] AS DECIMAL(38,12))) AS VARCHAR) AS tokens FROM (SELECT unnest(usage) AS u FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3) used WHERE u['unit'] = 'tokens';
```

Only token query expands usage. Absent token quantity remains null, not synthetic zero.

### S5-components — Service Gateway call counts components

```sql
SELECT subject_card_uid,count(*) AS calls FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3 AND (subject_card_uid IN ($4,$5) OR subject_card_uid IS NULL) GROUP BY subject_card_uid ORDER BY subject_card_uid NULLS LAST LIMIT 201;
```

No usage expansion on call counts.

### S6-components — Service Gateway costs components

```sql
SELECT subject_card_uid,currency,CAST(sum(CAST(cost AS DECIMAL(38,12))) AS VARCHAR) AS amount FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3 AND (subject_card_uid IN ($4,$5) OR subject_card_uid IS NULL) AND cost IS NOT NULL GROUP BY subject_card_uid,currency ORDER BY subject_card_uid,currency LIMIT 201;
```

Currencies separate; no float reduction.

### S7-components — Service Gateway tokens components

```sql
SELECT subject_card_uid,CAST(sum(CAST(u['quantity'] AS DECIMAL(38,12))) AS VARCHAR) AS tokens FROM (SELECT subject_card_uid,unnest(usage) AS u FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz AND workload_card_uid = $3 AND (subject_card_uid IN ($4,$5) OR subject_card_uid IS NULL)) used WHERE u['unit'] = 'tokens' GROUP BY subject_card_uid ORDER BY subject_card_uid NULLS LAST LIMIT 201;
```

Only token query expands usage. Absent token quantity remains null, not synthetic zero.

### G8 — Month unpriced calls

```sql
SELECT count(*) FILTER (WHERE cost IS NULL AND NOT refused AND (outcome = 'succeeded' OR usage IS NOT NULL)) AS unpriced
FROM bifrost.gateway.calls WHERE started_at >= $1::timestamptz AND started_at < $2::timestamptz;
```

$1/$2 are the UTC month through the current cut; preserve the existing requested period/tenant scope. Source: change/wyrd-ui-refresh H/gateway.ts:31-41,96-113. One Bifrost scalar on the Controls budget in addition to configuration P statements.

### J10 — Active override and pricing currency

```sql
SELECT deployment,model,bool_or(active) AS overridden FROM wyrd.gateway_model_pricing WHERE (deployment,model) IN (SELECT * FROM unnest($1::text[],$2::text[])) GROUP BY deployment,model ORDER BY deployment,model;

SELECT entry->>'currency' AS currency FROM wyrd.gateway_model_pricing WHERE active LIMIT 1;
```

Existing active currencies are constrained to agree at the governance owner, Q/gateway.rs:204-212. Missing active tenant currency falls back to the existing catalog default, not a new policy. Pricing uses five P data statements: model page with stored deployment, in-force page, override page, active currency, governance policy. History adds one. No per-model query. Controls uses policy + deployment models + currency, and separately G8 for the unpriced card.

### Y4 — Saved analytics listing final code

Keep Q/analytics.rs:471-519 list_query's existing validated optional-predicate construction and visibility arguments, producing one ordered LIMIT page. Its QueryBuilder alone is not a user defect and is not a reason to replace indexed predicates with broad optional-OR SQL. Delete only the opened-shape and unbounded collections in X26. Bind every value; paginate by updated_at,id, retain maintainer/granted/family visibility before LIMIT. One P data statement. This is final retained code, not a pending SQL redesign.

A34 — Exact inspection still reads PostgreSQL queue state. Verified core S/components/verification/service/inspection.rs:538-565 retained() opens a tenant transaction and calls queue.execution_status even for Action::Read; :491-497 is the separate mutation-authorization path. User effect: history depends on queue retention/SQL rather than retained Bifrost records. Settled storage ruling requires Bifrost-only history. CLOSE-02 splits the read path onto caller-bound InputResolver/E0 and retains the PostgreSQL queue path only for mutations/recovery coordination. Read history adds zero PostgreSQL queue statements; normal permission/Card-definition reads are counted independently. This is a verified core finding, not a reason to adopt VERIFY's PostgreSQL composed inspection. Tests cover an execution with its queue row absent and refuse cross-parent/tenant access. Authority: implementation-plan.md, Verification history ruling; Q5.

## Selected-report time and source bounds

D1/D2 bind $5/$6 to the actual retained checkpoint horizon and fixed cut; A7 binds those as $3/$4. Input records are identity lookups for the candidate execution set, not guessed observation-time windows. A retained result may outlive its input or checkpoint: exclude it from selected-outcome charts and label an empty response No retained selected report, never No execution ran or an invented success. Raw-result evidence remains separately inspectable by its existing authorized owner. If metadata cannot supply a finite retained start, omit the lower bound under P10; never substitute epoch or one-hour slack. Output and result scans retain the explicit ended_at range. This is the same selected-result rule as E0, specialized to result-time history instead of accepted-time discovery. Sources and grants are checked independently; the number of statements stays one per report panel. Verified contracts: B/verification/results.rs:15-22; B/verification/execution_inputs.rs:56-68; S/scribe_outbox.rs:645-695; architecture/bifrost-design.md, Verifier result recording and Query authorization. Runtime pruning remains future evidence.
