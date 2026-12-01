# Findings and mock gaps

Historical defect analysis, not an implementation contract. Later approved
[page owners](../closeout-001-sql/README.md) and
[branch disposition](../closeout-001-disposition.md) supersede replacement
proposals here; CLOSE-002 reconciliation is indexed [here](../closeout-002/README.md).

Static source dispositions; no executed plans or measurements. All core citations are change/wyrd-ui-refresh at bce7e1c5a. UI-relative paths start at crates/wyrd/wyrd-server/wyrd-ui. Branch-only citations are identified explicitly and have no core finding. SQL appears only in tasks; budgets are in each task.

| Audit finding | Verdict | Core evidence | User-visible effect | Fix | Task |
|---|---|---|---|---|---|
| 1 | Right | packages/ui/src/lib/observe.ts:1247,1319 | Wrong Service receives child-matched root counts. | Select roots with stamped WHERE filters; remove dedup and trace join. | CLOSE-2 |
| 2 | Right | packages/ui/src/lib/observe.ts:1287,1390 | Capped choices/counts and selected-first sorting hide data. | Separate totals/selectors/coverage; separate spans/logs queries and existing coverage rows merge by stamped identity for display; page 50 refs. | CLOSE-2 |
| 3 | Right | src/routes/t/[tenantKey]/+page.server.ts:48 | Home can omit the newest Service family. | Select latest readable stable version per family before LIMIT; count separately. | CLOSE-3 |
| 4 | Partly | src/lib/subject-host.ts:37; src/lib/overview.ts:464 | All-reader fetch grows; busy checks crowd out quiet checks. | One reader page and latest selected report per check; explicit history. | CLOSE-3 |
| 5 | Partly | src/lib/overview.ts:441,478 | Output LIKE can select unrelated text; feature data does exist. | Exact check identity and typed execution_outputs decoding; no result_features table. | CLOSE-3 |
| 6 | Right | packages/ui/src/lib/observe.ts:1725,1773 | PR history and guessed member windows lose generations/members. | Frozen table history/current/pin and bounded member summaries. | CLOSE-2 |
| 7 | Wrong for core | packages/ui/src/lib/observe.ts:1725; branch PR-REVIEWS observe.ts:1764 | Packed reviewRead exists only on the old branch. | Not adopted; branch salvage below excludes it. | CLOSE-2 |
| 8 | Right | packages/ui/src/lib/execution.ts:234 | Session opens up to 50 individual inspections. | Existing InputResolver supplies one member-summary page. | CLOSE-1 |
| 9 | Right | packages/ui/src/lib/schemas.ts:332; src/lib/verify-host.ts:14 | Failed cells and Failed/Repository facets are absent. | Typed failed-ID proposal and trusted Repository predicates before LIMIT. | CLOSE-1/CLOSE-2 |
| 10 | Right | packages/ui/src/lib/cards.ts:75; crates/wyrd/wyrd-sql/src/queries/cards/list.rs:117 | Local partial sort misses semantic predecessor. | Registry numeric columns plus version text ordering; branch scan discarded. | CLOSE-3 |
| 11 | Wrong for core | packages/ui/src/lib/cards.ts:124 | Core already follows one inventory cursor; branch replay is the defect. | Keep core behavior; branch replay not adopted. | CLOSE-3 |
| 12 | Right | src/lib/overview.ts:125 | Tagged verification shapes couple independent panels. | Separate workload/subject/binding aggregates. | CLOSE-3 |
| 13 | Right | src/lib/overview.ts:207,247 | Whole/bucket flags obscure scalar and timeline meanings. | Independent activity and observed scalar/timeline queries. | CLOSE-3 |
| 14 | Partly | src/lib/overview.ts:312; src/routes/t/[tenantKey]/cards/detail/ServiceOverview.svelte:147 | Extra this-Service/other-subject rows contradict the mock. | Declared component rows plus no component; Signals totals separate; branch paging discarded. | CLOSE-3 |
| 15 | Right | src/lib/overview.ts:401 | Model source-tag union couples unrelated source failures. | Independent spans/logs/metrics summaries. | CLOSE-3 |
| 16 | Right | packages/ui/src/lib/observe.ts:236,316,1098 | Stat/facet packing obscures results and source failures. | One scalar/timeline per stat and one query per facet. | CLOSE-2 |
| 17 | Partly | packages/ui/src/lib/observe.ts:1552,1606; packages/ui/src/lib/schemas.ts:279 | Verify packing is real; lifecycle/checkpoint interpretation is necessary. | Separate bounded list reads and independent facets/charts; preserve selected-result semantics. | CLOSE-2 |
| 18 | Right | src/lib/gateway.ts:68,156 | Marker-expanded calls distort or obscure counts/cost. | Separate call, cost, token, latency and model reads. | CLOSE-3 |
| 19 | Partly | packages/ui/src/lib/plot.ts:43,90 | Generic sums/ranks change chart values; recordedSeries already largely preserves points. | Reuse render-only grouping without generic arithmetic or tail folding. | CLOSE-2 |
| 20 | Partly | packages/ui/src/lib/observe.ts:601,923 | Counters already use SQL; histograms use browser math. | Plain weighted histogram SQL; delta sum(value), cumulative per-series bucket max(value)-min(value) then SQL sum; resets are an accepted limitation. | CLOSE-2 |
| 21 | Partly | src/lib/service-charts.ts:72,95,148 | Custom metrics belongs in mock; unbounded discovery and money math do not. | Paged identities/panels, restored drift and currency-separated SQL totals. | CLOSE-3 |
| 22 | Right | crates/wyrd/wyrd-server/src/components/rum/sql.rs:107 | Tagged sections mix vital/resource/support populations. | Separate panel reads; preserve latest vital per view. | CLOSE-3 |
| 23 | Partly | crates/wyrd/wyrd-sql/src/queries/gateway.rs:246,327 | JSON envelopes/recursive key walk complicate page and drawer. | Ordinary bounded rows and separate policy/history; retain cache/admission semantics. | CLOSE-3 |
| 24 | Partly | crates/wyrd/wyrd-sql/src/queries/cards/lookup.rs:367,439 | Synthetic count row/version arrays obscure Repository results. | Separate page/count; retain reach, selected policy, readiness and viewer visibility. | CLOSE-3 |
| 25 | Partly | crates/wyrd/wyrd-sql/src/queries/auth/principal_directory.rs:50; queries/auth/roles.rs:58 | Core has per-row grant/count subplans; all-grants branch envelope is not core. | Bounded directory plus set assignments/grouped holders; branch envelope not adopted. | CLOSE-3 |
| 26 | Partly | crates/wyrd/wyrd-sql/src/queries/analytics.rs:471,526,597 | Unpaged revisions/references and opened tags are real; QueryBuilder is not itself wrong. | Separate existing exact/dependency owners and keyset pages; retain valid predicate builder. | CLOSE-3 |
| 27 | Right | packages/ui/src/lib/observe.ts:1860; packages/ui/src/lib/execution.ts:103 | Identity evidence lacks SQL ceilings/trusted lifetime bounds. | Ceiling+1 and trusted range when available; explicit identity-only exception otherwise. | CLOSE-1/CLOSE-2 |
| 28 | Partly | src/lib/ui-pages.test.ts:989,2023; src/lib/ui-library.test.ts:308; src/lib/gateway.test.ts:119 | Packing assertions prevent simplification; membership behavior tests remain valuable. | Rewrite structure pins as mock population, ordering, grants and fixed-budget behavior. | All three |

| Mock gap | Verdict and evidence on change/wyrd-ui-refresh | User-visible fix | Task |
|---|---|---|---|
| Home action detail | Right: design/mock/src/pages/Home.svelte:24 versus src/routes/t/[tenantKey]/+page.svelte:114. | Stored failed requirement and drift score/threshold with independent totals. | CLOSE-3 |
| Overview population | Right: design/mock/src/observe/Overview.svelte:143 versus packages/ui/src/lib/observe.ts:1319. | Root stamped identity, selection in WHERE and common population. Settled. | CLOSE-2 |
| Verify Failed/Repository | Right: verification-workflow-ui/design/mock/src/Verify.svelte:30 versus packages/ui/src/lib/schemas.ts:332. | Filter before pagination; one typed failed-ID column proposed, trusted Repository identity. | CLOSE-1/CLOSE-2 |
| Service Charts drift/Custom metrics | Partly: design/mock/src/pages/ServiceCharts.svelte:169,269 versus src/lib/service-charts.ts:54,95. | Restore drift and retain existing mocked Custom metrics with paging. | CLOSE-3 |
| Service subjects | Partly: design/mock/src/pages/Service.svelte:220 versus ServiceOverview.svelte:147. | Declared components plus no component; remove extra rows. Settled. | CLOSE-3 |
| Model/Data latest checks | Right: design/mock/src/pages/Data.svelte:61 and Model.svelte:117 versus src/lib/overview.ts:464. | Latest selected report per check on an explicit check page; separate selected history. | CLOSE-3 |
| Histogram Open in Query | Right: packages/ui/src/lib/observe.ts:825 versus :923. | Expose the weighted histogram producing SQL; zipped bounds/counts, finite upper bounds only, overflow dropped. | CLOSE-2 |

| Additional observation | Verdict and core evidence | User-visible effect and fix | Task |
|---|---|---|---|
| Retained inspection uses queue | Right: crates/wyrd/wyrd-server/src/components/verification/service/inspection.rs:538. | Read history through InputResolver/Bifrost; coordination mutations stay separate. | CLOSE-1 |
| Lifecycle table comment | Partly: tables/verification/execution_events.rs:18 versus crates/wyrd/wyrd-server/src/scribe_outbox.rs:645 and verification/results.rs:458. | Keep status events and sequence-selected checkpoints; correct incomplete comment. | CLOSE-1 |
| Usage viewer elevation | Right: crates/wyrd/wyrd-server/src/components/usage/service.rs:269. | Viewer query uses viewer grants; internal writer stays internal. | CLOSE-3 |
| Subject filter allowlists | Right: packages/ui/src/lib/schemas.ts:247,315,322 versus tables/traces/spans.rs:134. | Expose existing subject fields consistently without a new Card filter. | CLOSE-2 |
| PR payload bookkeeping | Right: packages/ui/src/lib/schemas.ts:273 versus PR-REVIEWS components/github/pull_requests.rs, hand_off. | Read frozen generation/member identity; remove stale inputs JSON fields. | CLOSE-2 |
| RUM selected/page union | Right: crates/wyrd/wyrd-sql/src/queries/rum.rs:144. | Independent selector and exact authorized application read. | CLOSE-3 |

In this table, tables/ means crates/vala/vala-bifrost-redux/src/tables/. verification-workflow-ui/ means changes/active/verification-workflow-ui/. ServiceOverview.svelte is src/routes/t/[tenantKey]/cards/detail/ServiceOverview.svelte. These are path roots, not new code names.

## Verified name corrections

Bifrost uses traces.spans/start_time_unix_nano, logs.records/time_unix_nano, metrics.points/time_unix_nano; their time fields are timestamps. workload_card_uid and subject_card_uid exist; no Bifrost tenant_id exists. Error status is integer 2, root parent is NULL. Verified: tables/traces/spans.rs:76,161; tables/logs/records.rs:25; tables/metrics/points.rs:112; tables/managed_columns.rs:62. Query authorization binds tenant/parent scope as the viewer: architecture/bifrost-design.md, Query authorization, especially :2438.

Metric scalars are int_value/double_value; histogram_count/sum are not samples. Delta temporality is 1, cumulative is 2; series_id distinguishes streams. Verified: tables/metrics/points.rs:112; packages/ui/src/lib/observe.ts:608,834. percentile_cont and approx_percentile_cont accept numeric inputs in the pinned dependency; date_bin and last_value ordered aggregates are installed through default Oracle features. Verified: Cargo.toml:306; oracle/session.rs:20; pinned dependency functions-aggregate/src/approx_percentile_cont.rs:77 and percentile_cont.rs:105. Weighted histogram SQL uses explicit_bounds/bucket_counts, not histogram sums: pinned datafusion/functions-aggregate/src/approx_percentile_cont_with_weight.rs:90; datafusion/physical-plan/src/unnest.rs:1253,1299 confirms positional zip with NULL padding. Drop overflow; counter resets are an accepted limitation.

PostgreSQL version_major/minor/patch and version_is_prerelease already exist; version_precedence does not. current_tenant() exists, but manual tenant predicates on TenantConn reads violate the narrower SQL directory rule. Card statuses include pending/active/deprecated/failed/expired/deleted; exact live reads and inventory have different established predicates. Description comes from spec, not a description column. Verified: migrations/20260601000006_cards.sql:23; migrations/20260601000000_platform.sql:28; migrations/20260601000014_card_declaration_operations.sql:54; crates/wyrd/wyrd-sql/AGENTS.md, Queries; queries/cards/list.rs:129. Here migrations/ and queries/ mean crates/wyrd/wyrd-sql/migrations/ and src/queries/ respectively.

Drift detail is execution_outputs.output joined by result_id, with raw observations in drift.observations. Queued outcomes require the selected checkpoint result, not every produced result. verifier_ref is approved branch salvage, and failed_requirement_ids is a new proposal, neither claimed present in core. Verified: architecture/bifrost-design.md:461; tables/verification/results.rs:15; tables/verification/execution_outputs.rs:18; implementation-plan.md, Verifier labels ruling.
