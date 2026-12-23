# Deletion and salvage list

Status: proposed. No deletion or Git mutation was performed. All core locations below are on change/wyrd-ui-refresh at bce7e1c5a; abbreviations are in findings-disposition.md. Delete an obsolete implementation/assertion after its stated replacement exists. Do not delete functional coverage, old branches or historical evidence.

## (2) Core code

| ID | Exact deletion/rewrite boundary | Replacement and task |
|---|---|---|
| X01 | L/observe.ts:1247-1253 rootsOf; Binds.roots at :145 only for Overview; ROOT_P at :1257; Overview trace-membership join :1319-1329. | O1-O5, plain root predicates; CLOSE-04. Keep trace investigation membership logic outside Overview. |
| X02 | L/observe.ts:1287-1304 keyed/perService, selected CASE at :1300,1319,1321; :1313-1314 grouping sets; :1390-1443 flagged/pooled row splitting, choices/coverage derived from capped display rows. | O1-O12 independent sections; CLOSE-04. Delete only owner-local keyed, not unrelated keyed(result) utility. |
| X03 | Q/cards/field_resolver.rs:11-13,21,63-66 name_version docs/entry/mapping; :125 name_version_in_compiles_to_one_bound_array test. L/observe.ts:1210-1220 MAX_FILTER_BYTES/FILTER_FRAME and :1459-1485 greedy identity/filter paging callers. | Existing cards.lookup exact refs/UIDs, one bounded request; CLOSE-04. Keep card_uid filter and its tests. |
| X04 | R/t/[tenantKey]/+page.server.ts:48-57 Service Map/family local semver selection and :80 complete-family claim from partial list. | V1 plus separate exact count; CLOSE-07/08. |
| X05 | L/cards.ts:53-55 VERSION_PAGES, readVersions :75-94 multi-page preload and sort; loadVersionDiff :430-435 local predecessor fallback that searches that capped list. | V2/V3 single-page semantic owner, CLOSE-07. Preserve SHARED per-load memo and inventory cursor at :124-145. |
| X06 | H/overview.ts:68 DETAIL; :140-162 sets/wanted/flags builder, :166-188 mixed verification decoder, obsolete Verification mixed-shape result fields. | A1-A3/A7 independent typed panel data; CLOSE-08. Keep occurrence identity and ordinary binds utility if still used. |
| X07 | H/overview.ts:217-232 activity whole/bucket grouping/decoder; :251-259 observed whole/bucket grouping/decoder. | A4/A5 and A6a/A6b; CLOSE-08. |
| X08 | H/overview.ts:317-320 subject/whole span shape; :327-383 marker-usage and four-group Gateway shape/decoder. | S1/S2, G scalar/component queries; CLOSE-08. No span-identity dedup added. |
| X09 | R/t/[tenantKey]/cards/detail/ServiceOverview.svelte:148-153 this Service and other subject rows, plus only the recordedBy/byUid reconstruction used exclusively for them. | Declared rows plus null no component, S1. Keep declaration graph and Signals totals; CLOSE-08. |
| X10 | H/overview.ts:402-411 within, UNION source tags/null padding/of(source). | M1-M3 independently loaded Model telemetry; CLOSE-09. |
| X11 | H/subject-host.ts:37-49 baselineReaders cursor-exhaustion loop; :64-69 all-reader accumulation; H/overview.ts:464-475 chunk fan-out/global sort/slice; driftQuery :444-445 LIKE and defending comment. | One explicit reader page; D1/D2; CLOSE-09. Keep typed drift decode at :478-500, move to shared server owner. |
| X12 | H/overview.ts:520-527 nameVerifiers result-label registry listing; H/subject-host.ts:75-78 unnamed-result label lookup and Home actions label listing at R/+page.server.ts:88-97. | Retained verifier_ref from CLOSE-02, no result-only label lookup; CLOSE-08/09. Keep exact Verifier definition navigation's independent authorization. |
| X13 | L/observe.ts:236-286 statQueries synthetic populations, s-index/m-index columns, wholeRows splitting; :316-369 facetsQuery grouping/typed f-index/rank/ facetValues; :1098-1120 packed trace summary representation. | T3-T5 literal per-panel SQL; CLOSE-05. Delete duplicate portable-vs-packed SQL family, keep exact executed SQL/binds for each actual panel. |
| X14 | L/plot.ts:43-75 timeSeries sum/rank/tail fold and sorting; :103 redundant point sorting in recordedSeries. | Existing typed grouping loop :90-100 without value changes, ordered server rows; CLOSE-05. Preserve legitimate chart-specific other in E3. |
| X15 | L/observe.ts:601-630 dynamic mixed metric-summary protocol, :711-723 repeated-summary dedup, :825-845 histogram cross-panel intermediates, :849-885 Tally/Group/bucketPercentile analytics and :923-987 histogramWindows reduction. | N1-N4 one domain normalization at SQL/server owner, separate chart/summary/distribution. Move needed reset/precision logic; do not delete semantics. CLOSE-06. Formatting helpers such as bucketLabel may remain render-only. |
| X16 | L/schemas.ts:263-285 SINCE slack, UI EXECUTIONS lifecycle relation and stale JSON PR projections; L/observe.ts:1552-1585,1606-1652 verifyDiscoveryQueries/discoveryRows facet/index multiplexing. | Server E0-E4, existing status-event semantics; CLOSE-02/03. Keep existing viewer grants; no SYSTEM workaround. |
| X17 | L/execution.ts:87 MEMBER_READS and :234-237 per-member inspections; :103-110 identity queries/slack history SQL replaced at their owner. | Bounded member page, E0/D2/P4; CLOSE-02/03. Do not delete independently selected publications/details/feedback. |
| X18 | L/observe.ts:1723 REVIEW_SET_ROWS, :1725-1732 REVIEW_SETS_OF/REVIEW_SETS/REVIEW_MEMBERS/REVIEW_SET, :1739-1745 reviewSets Map, :1773-1776 guessed millisecond member bounds. | P1-P4 plus E0 member page; CLOSE-03. Retain honest missing input/checkpoint/result/output distinctions. |
| X19 | L/observe.ts:1860-1865 waterfall no-ceiling SQL; :1879-1891 span detail no-ceiling SQL. | T7/T8 ceiling+1 and explicit P10 exception; CLOSE-05. Keep full-trace navigation semantics. |
| X20 | H/service-charts.ts:70-75 cost cast/NULL usage marker, :95-104 all-metric-name query, :148-158 metricCharts splitting, :161-175 costTotal Number reduction; :85-86 source-tag UNION chart if coupling independent span/log panels. | C1/N/G5/G6, separate span/log queries and existing Chart rendering; CLOSE-10. Do not delete the Custom metrics region: it is in M/pages/ServiceCharts.svelte:269-276. |
| X21 | H/gateway.ts:68-93 grouping/marker read, :156-180 set decoder and maps required only for shape flags. | G1-G7 and typed panel results; CLOSE-11. Keep RANGES, formatting, exact decimal strings and separately authorized controls. |
| X22 | Q/gateway.rs:246-264 DEPLOYMENTS_VIEW_SQL JSON envelope, :268-288 CONTROLS_VIEW_SQL envelope, :327-399 PRICING_VIEW_SQL recursive key walk/nested page/history; S/components/gateway/service/views.rs:91-125 envelope-only StoredDeploymentState/StoredModel/StoredHistory decoding. | J1-J4 typed sections; CLOSE-11. Keep actual in-force pricing/currency semantics and cache/admission snapshot owner. |
| X23 | S/components/rum/sql.rs:107-151 RumSql::performance conditional section key, view/resource/vital multiplexing and place rank. Q/rum.rs:144-175 RumApplicationListed.selected and application_page selected/page UNION. | U1-U4 plus separate ordinary app selector/exact app read; CLOSE-12. Keep latest-per-view domain rule and authorization for selected app. |
| X24 | Q/auth/principal_directory.rs:50-75 assignable_principals_sql correlated role JSON; :25-27 correlated first-issuer lookup; Q/auth/roles.rs:58-71 LIST_ROLES_SQL correlated per-role count. | J5-J7 and one bounded issuer-label set read; CLOSE-13. Keep direct/group grant semantics and principal eligibility. |
| X25 | Q/cards/lookup.rs:378-381 version arrays; :439-442 synthetic counted empty-row join; CountedRow/null page decoding :444-460. | K1/K2 ordinary domain rows and separate scalar, CLOSE-14. Do not drop reachable undeclared repositories, selection/readiness or visibility predicates. |
| X26 | Q/analytics.rs:597-621 ASSET_QUERY_SQL opened discriminator/UNION and opened decoder; :526-546 unbounded revision/reference reads. | Existing ASSET_AT_SQL/PINS_SQL at :95-121; Y1-Y3 paged collections; CLOSE-14. list_query :471-519 may retain its simple optional-predicate builder if it preserves index plans; builder existence alone is not a defect. |
| X27 | S/components/usage/service.rs:269-275 SystemReadAuthority for viewer reports; its SYSTEM-only read documentation :238-240. | Caller-bound report query; Z1 unchanged DISTINCT, CLOSE-15. Keep internal accounting writer/projector authority. |

X29 — Core Q/rum.rs:144-175 selected/page packing, also missed by the original audit. CLOSE-12 deletes RumApplicationListed.selected and replaces application_page with U5a/U5b. Its :566 one-statement proof becomes ordinary selector/exact-app permission and paging behavior.

X30 — Core S/components/verification/service/inspection.rs:538-565 read retained() queue lookup and transaction dependency -> Bifrost-only caller-authorized read branch using InputResolver/E0 in CLOSE-02. Keep :491-497 and mutation paths for coordination; never erase authorization. B/verification/execution_events.rs:18-31 comment is updated to describe both checkpoint and status events; S/scribe_outbox.rs:645-695 status producer remains.

## Tests, fixtures and assertions to replace

These boundaries identify assertions/fixture protocols, not instructions to delete whole behavioral tests. Every replacement remains at the existing owner; no new harness. Source: change/wyrd-ui-refresh.

| ID | Delete/rewrite | Behavior that replaces the pin; owner |
|---|---|---|
| X28a | H/ui-pages.test.ts:989-997 GROUPING SETS and six-CTE regex; facet-index CASE/rank assertions. | Pending/running/completed/direct, selected versus orphan results, top-three-plus-other, failed/repository filters, denial and 13-query ceiling; CLOSE-02. |
| X28b | H/ui-pages.test.ts:1159 supporting() recognizes grouping SQL. H/ui-pages.integration.test.ts:99 grouped detection. | Identify fixture reads by actual panel owner/ordinary result schema; hold a specific panel and prove unrelated panels render. CLOSE-04/05/08. Do not add a new fixture engine. |
| X28c | H/ui-pages.test.ts:2023-2035 exact [5,1], five-read count and name_version filter literal. | Correct root ownership under child-Service mismatch, 18B/one lookup fixed ceiling, exact descriptions, grant denial and selection WHERE; CLOSE-04. |
| X28d | H/ui-library.test.ts:271 grouping-facet SQL fixture, :308 GROUPING SETS expectation; :1546-1557 scalar/timeline packing literals. | Unequal groups and correct scalar/timeline/facet outputs; parameterization and fixed ceiling at two sizes; CLOSE-05. |
| X28e | H/ui-library.test.ts:1504-1516 whole trace SQL string equality. | Preserve the behavior: child-matching trace is found, displayed trace IDs are counted in one batch, full-trace counts not limited to guessed clock slack. Delete exact SQL spelling only. CLOSE-05. |
| X28f | H/gateway.test.ts:119-129 marker rows, one scan, GROUPING SETS and CASE-percentile literal. | Empty/no usage, multiple usage entries, refused vs failed, exact percentiles and separate currencies with one call counted once; fixed G1-G7 ceiling. CLOSE-11. |
| X28g | S/components/rum/sql.rs:162-200 every_read_is_few_pruned_bounded_statements one-statement promise; Q/rum.rs:566 selected/page one-statement assertion. | Correct latest-per-view p75, resource failures, unsupported vitals and sample-rate counts; separate app/list and U queries, pruning and grants. CLOSE-12. |
| X28h | H/ui-pages.test.ts:2617 isActivity grouping signature; :2638 held whole-range signature. H/ui-fixtures.ts:407 facetsFor grouping parser, :434 wholeFor parser, :451-452 dispatch and :920 Overview grouping detector. | Typed homogeneous fixtures for the actual panel SQL/result; retain held-response/independent scheduling assertions. CLOSE-04/05/08. |
| X28i | H/ui-library.test.ts:351-386 generic sum/fold/rank assertions; H/ui-pages.test.ts:367-448 bucketPercentile/histogramWindows assertions and imports :14-16; H/ui-library.test.ts:103,1955 histogramWindows import/use. H/service-charts.test.ts:3,37-42 metricCharts/costTotal assertions are owned by CLOSE-10. | Renderer keeps points unchanged; OTLP reset/histogram math tests move once to SQL/server owner. CLOSE-05/06. Keep typed caption and empty-gap tests. |

## Superseded records and packet sections

CLOSE-00 adds a short superseded notice; it does not delete or rewrite historical evidence. Authority: design/closeout.md, A5 and D3.

- review/ui-performance-audit/TASK-001.md through TASK-009.md and UNOWNED.md: packing/minimum-statement prescriptions replaced by the corresponding CLOSE task. Retain confirmed user defects with the mapping in findings-disposition.md.
- tasks/TASK-002-observe.md, S01a page-read table and r2/r3 name_version sections; TASK-001 overview/subject/version read tables; TASK-003 Service Charts all-name metrics read table; TASK-005 one-scan Gateway table; TASK-008 one-statement RUM table; UIPERF-UNOWNED related/label tables where superseded. Preserve requirements and historical measurements; label old read designs replaced by this proposal's query catalog after approval.
- implementation-plan.md:544 PR ruling's one joined Bifrost query clause only: superseded by plain history/current/pin/member reads. Keep table, generation identity, frozen pins, authorization, selected results and Oracle work. Same document, Maintainer hard rules item 2: approved A1 replacement.
- review/uiperf-001-r1 open FIND-TASK-001-18..22; review/uiperf-002-r1 open FIND-TASK-002-7..9 and UIPERF-002-1..6; review/uiperf-verify-r1 open findings; review/uiperf-principals-r2 open findings; PR-REVIEWS branch review/uiperf-pr-reviews-m1 FIND-1..11: mark old candidate reviews historical and no longer delivery gates. Carry source-backed defects into named CLOSE tasks, not a fresh round on the old branch.
- Do not label a rejected/not-adopted branch implementation FIXED or PASS. Its disposition is not adopted. Any kept fix must pass on the core candidate. Source: STATE.md, Open tasks; the named verdict files, Prior closure/coverage sections.

## BRANCH SALVAGE

Old branches are evidence only. Do not merge, rebase, cherry-pick a whole mixed commit, switch worktrees, or resolve conflicts. Port named source hunks sequentially into core; regenerate generated projections from their owners, never copy generated files. All other hunks in each listed commit are discarded from delivery, not deleted from Git. Commit/hunk identities below were read with git show/log. No branch verdict is adopted as final evidence.

### Branch-only audit findings

- Audit 7: PR-REVIEWS L/observe.ts:1764-1805,1876-1889 reviewRead/SET_OUT/current-page-chosen tags and assembled nested member arrays: right on that branch. Not adopted. P1-P4/E0 replace it in CLOSE-03. Kept frozen-member contract is not permission to return every member/output in one nested array.
- Audit 10 predecessor: TASK-001 Q/cards/list.rs:263-330 scans prereleases on two version lines then picks in Rust: right for that branch, not adopted. V2/V3 replace it under P1; CLOSE-07.
- Audit 11: TASK-001 L/cards.ts:125-152 input.pages replay loop: right for that branch, not adopted. Core L/cards.ts:124-145 already uses one cursor. CLOSE-07 protects the existing behavior.
- Audit 14 branch additions: TASK-001 H/overview.ts:320-413 pageOthers/ServiceSubjects/dense rank and cross-source cursors; subjectsJson/parseSubjects and custom $map serialization: right, not adopted. Settled Q3 removes the need. CLOSE-08.
- Audit 25 branch access read: PRINCIPALS Q/auth/principal_directory.rs:126-159 all-grants JSON envelope: right, not adopted. Compact scalar summary counts at :161-175 and bounded issuer/Operator pages are useful named salvage; J5-J7 replace per-row/whole-grant aggregation in CLOSE-13.


### task/wyrd-ui-refresh/TASK-001

- dd70869aa: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.
- dfa4d4b62: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.
- bc1c37939: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.
- 348d3330d: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.
- 1030dc5e2: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.
- acad25fe4: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.
- 8591d4abb: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.
- f87aa4696: discard merge result from delivery. Read individual source commits only; never replay this integration.
- 8c85cbb2b: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.
- b252f456a: discard merge result from delivery. Read individual source commits only; never replay this integration.
- b48a122d2: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.
- d63c6f97b: discard merge result from delivery. Read individual source commits only; never replay this integration.
- 48657fa6f: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.
- 7f2c52ced: discard merge result from delivery. Read individual source commits only; never replay this integration.
- 5993baab6: discard from delivery. Not adopted under the settled closeout direction: branch-only subject paging, recursive family walk, local version sorting, prerelease scans and their assertions are replaced by V/S queries in core.

### task/wyrd-ui-refresh/TASK-002

- de1713131: discard from delivery. Not adopted: entry-span population, span dedup, query packing or folding conflicts with settled D1/A1-A3. Only bf04f2c1d enrichment is named salvage.
- 979133ed1: discard from delivery. Not adopted: entry-span population, span dedup, query packing or folding conflicts with settled D1/A1-A3. Only bf04f2c1d enrichment is named salvage.
- 790f67e18: discard from delivery. Not adopted: entry-span population, span dedup, query packing or folding conflicts with settled D1/A1-A3. Only bf04f2c1d enrichment is named salvage.
- 20f19d1d5: discard merge result from delivery. Read individual source commits only; never replay this integration.

#### bf04f2c1d — selective salvage

CLOSE-04: only removal of name_version identity batching and exact valid-ref cards.lookup enrichment. Use existing executor cards.lookup directly with refs and include_inbound false; the imported lookupCards helper does not exist in core. CardLookupRequest fields are verified in wyrd-spec/src/registry/lookup.rs:31-45. Never restore missing exports or packed Overview SQL.

- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts: +11, +17, +1214,0, +1406, +1459,4, +1464.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- 15aa522e8: discard merge result from delivery. Read individual source commits only; never replay this integration.
- 9aec7b437: discard merge result from delivery. Read individual source commits only; never replay this integration.

### task/wyrd-ui-refresh/UIPERF-PR-REVIEWS


#### a1a62551f — selective salvage

CLOSE-01: generation table/registration, protected admission, frozen source pins/producer and staged fence. Replace its pre-commit wait/recovery pieces with the approved FIND-8 design; no UI hunks.

- crates/vala/vala-bifrost-redux/src/gate/mod.rs: +48,2, +647,2.
- crates/vala/vala-bifrost-redux/src/namespaces.rs: +30,2, +37, +49, +66, +91.
- crates/vala/vala-bifrost-redux/src/oracle/mod.rs: +4104,4, +4109, +4112, +4144,8, +4156,5.
- crates/vala/vala-bifrost-redux/src/tables/github/mod.rs: +1,11.
- crates/vala/vala-bifrost-redux/src/tables/github/pull_request_reviews.rs: +1,353.
- crates/vala/vala-bifrost-redux/src/tables/mod.rs: +33, +50, +1295,2, +1314, +1319.
- crates/vala/vala-bifrost-redux/src/tables/staged.rs: +37,3, +58, +73, +82, +183, +192,4, +200,5, +206,10, +283.
- crates/vala/vala-bifrost-redux/src/usage.rs: +177,2.
- crates/wyrd-spec/src/github_connection.rs: +150,2, +153,2.
- crates/wyrd-spec/src/verification/execution.rs: +559,2, +562,3, +567,3, +579,0, +587,0.
- crates/wyrd/wyrd-server/src/components/github/app.rs: +118,0, +124,0.
- crates/wyrd/wyrd-server/src/components/github/delivery.rs: +457, +483,2, +491, +529,5.
- crates/wyrd/wyrd-server/src/components/github/pull_requests.rs: +23,9, +38, +45, +60,2, +68, +178,0, +212,0, +424, +464,11, +483,3, +509, +515,10, +526,0, +530,3, +534,3, +572, +599, +734,9, +779, +787,0, +813, +859,45, +979,44, +1095,0, +1126,0.
- crates/wyrd/wyrd-server/src/scribe_outbox.rs: +94,2, +341,4, +746,2, +781,3, +788, +802, +822, +859,3, +2326.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs: +55,2, +3421, +3769, +3791, +3793, +3795, +3969.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs: +17,4, +35, +75,4, +102,0, +221,24, +252,9, +264,5, +277,6, +285,3, +430,2, +434,2, +447,25, +476,3, +493, +552,2, +569,5, +614, +620,2, +623, +637,2, +902,3, +919, +923, +928, +963, +986, +993,0.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### ef340bed3 — selective salvage

CLOSE-01: GitHub Forge namespace registration and sorted-limit functional/pruning fixture, not old performance claims.

- crates/vala/vala-sql/migrations/20261127001000_forge_github_namespace.sql: +1,7.
- crates/vala/vala-sql/src/row_types/forge_tasks.rs: +113.
- crates/wyrd/wyrd-testing/tests/bifrost/oracle/main.rs: +38.
- crates/wyrd/wyrd-testing/tests/bifrost/oracle/sorted_limit.rs: +1,535.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### 5f7c51896 — selective salvage

CLOSE-01: sorted LIMIT through persisted/live/native sources; keep all changed Oracle source hunks.

- crates/vala/vala-bifrost-redux/src/oracle/exec.rs: +1305, +1331,7, +1344,5, +1356,8, +1790,4, +1805, +1809,16, +1833,2, +1841,2, +1874,4, +1892, +1903, +2838, +3642,245.
- crates/vala/vala-bifrost-redux/src/oracle/follower.rs: +567.
- crates/vala/vala-bifrost-redux/src/oracle/live.rs: +449,2, +457,31, +811,8, +849,2, +872,40, +1010,2, +1031,5, +1893,90.
- crates/vala/vala-bifrost-redux/src/oracle/mod.rs: +2990.
- crates/vala/vala-bifrost-redux/src/oracle/nested_pushdown.rs: +555, +1287.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### cbff231b6 — selective salvage

CLOSE-01: multi-day bounded-order/pruning scenarios; rewrite assertion count if tied to packed page SQL.

- crates/wyrd/wyrd-testing/tests/bifrost/oracle/sorted_limit.rs: +37, +44, +47.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### 04f4b1b9b — selective salvage

CLOSE-01: approved five-key layout cap and observed_at/generation tie order.

- crates/vala/vala-bifrost-redux/src/catalog/layout.rs: +58, +2251, +2332, +2337, +2339, +2344, +2347, +2349,2, +2353.
- crates/vala/vala-bifrost-redux/src/tables/github/pull_request_reviews.rs: +203, +256,2, +280.
- crates/wyrd-spec/src/vala/api.rs: +590.
- crates/wyrd-spec/src/vala/error.rs: +968.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### db7ae8cf5 — selective salvage

CLOSE-01: frozen title/full_name/cause and Repository-reader admission. Preserve parent masking; no broader namespace grant.

- crates/vala/vala-bifrost-redux/src/oracle/mod.rs: +4027,2, +4031,2, +4063,2, +5608,2, +5645,11.
- crates/vala/vala-bifrost-redux/src/tables/github/pull_request_reviews.rs: +14,2, +30,5, +48,8, +130,6, +223,5, +236,3, +269,3, +287,2, +342,3.
- crates/wyrd/wyrd-server/src/components/github/app.rs: +119,4, +131,2.
- crates/wyrd/wyrd-server/src/components/github/pull_requests.rs: +59,3, +89,7, +114, +159,15, +182,4, +202,2, +217,5, +223,2, +287, +289, +313,10, +486, +504, +536,2, +541, +543,8, +564,3, +1052,3, +1094,2, +1098, +1109,5, +1116, +1121,6, +1127,0, +1129,3, +1149, +1170,2.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs: +54,3.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs: +470,49.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### 87d8ff51b — selective salvage

CLOSE-03: provider host/repository_id read identity, history cursor and generation pin URL fields only. Exclude any packed query, decoder or one-statement assertion, even in these paths.

- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts: +153, +155,2, +158,2, +161,17, +278, +292, +711,6.
- crates/wyrd/wyrd-server/wyrd-ui/src/lib/repositories-host.ts: +41,24.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/repositories/[name]/+page.svelte: +16, +29, +37.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+page.server.ts: +8,5, +19,7.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+page.svelte: +3,3, +16, +22, +27,3, +42, +47, +52,2.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### d3ccdb82e — selective salvage

CLOSE-03: retained history continuation and exact-pin behavior cases only, replace packed SQL expectations with P1-P4.

- crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.integration.test.ts: +15, +52, +54,2, +2651,95.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### 90ceacbc9 — selective salvage

CLOSE-01: frozen admission fixture values only; do not copy evidence records.

- crates/wyrd/wyrd-testing/tests/bifrost/oracle/sorted_limit.rs: +414,3.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### a85e4861d — selective salvage

CLOSE-01: footer-free planning implementation and relevant cancellation/pruning tests.

- crates/vala/vala-bifrost-redux/src/oracle/exec.rs: +32,3, +43,0, +63, +64,0, +1245,5, +1263, +1302,6, +1310,18, +1353,2, +1356,4, +1404,2, +1443,5, +1613,3, +1617,8, +1628, +1630,18, +1648,0, +1656,4, +1682,6, +1703, +1733,4, +1807,2, +1826, +1843, +3660, +3721,3, +3729, +3849,54.
- crates/wyrd/wyrd-testing/tests/bifrost/oracle/distributed.rs: +3567,5, +5004,5, +5100,2, +5104, +5327,2, +5331.
- crates/wyrd/wyrd-testing/tests/bifrost/oracle/published.rs: +304,3, +308,4, +318,2, +321, +324,3, +329,3, +341, +350, +352, +371, +381,10, +393, +397, +401, +404,3, +486, +488.
- crates/wyrd/wyrd-testing/tests/bifrost/oracle/sorted_limit.rs: +72,2, +279,6, +294,0, +298,9.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### e7f27ab4d — selective salvage

CLOSE-01/03: existing native StatementCapture plumbing and two-size scenario. Discard exactly-one-Bifrost-query expectation; regenerate native declarations from source.

- crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-review-budget.integration.test.ts: +1,122.
- crates/wyrd/wyrd-testing/src/server.rs: +1370,59.
- crates/wyrd/wyrd-testing/src/statements.rs: +37,19.
- sdks/wyrd-sdk-ts/native-testing/src/lib.rs: +58,3, +125,83, +898,26, +977,5, +1006, +1040, +1043,9, +1148.
- sdks/wyrd-sdk-ts/wyrd/tests/support/server.ts: +239,2, +290.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### b73be90b1 — selective salvage

CLOSE-01: newest-first published file order in every session, all production hunks.

- crates/vala/vala-bifrost-redux/src/oracle/analytical.rs: +6817,4, +6822.
- crates/vala/vala-bifrost-redux/src/oracle/exec.rs: +3960,81.
- crates/vala/vala-bifrost-redux/src/oracle/live.rs: +813, +819,4, +850, +880,6, +894, +1476,3, +1486,0, +1531,3.
- crates/vala/vala-bifrost-redux/src/oracle/session.rs: +5,4, +24,3.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

### task/wyrd-ui-refresh/UIPERF-VERIFY

- 378cc6b16: discard merge result from delivery. Read individual source commits only; never replay this integration.
- 792b9043e: discard from delivery. Test/evidence-only or stale remediation: preserve historical record, write candidate-bound behavior evidence in core.

#### 898907b00 — selective salvage

CLOSE-02: MemberPage/GroupMember bounded response types and retained member-summary decoder only. Do not adopt review sets, SYSTEM context, PostgreSQL inspection or an hour-slack query. Rewrite summary SQL as E0.

- crates/wyrd-spec/src/verification/execution.rs: +1297,201.
- crates/wyrd/wyrd-server/src/verification/inputs.rs: +34,2, +39, +254,30, +347,4, +358, +361, +369, +371,2, +374,183, +873,5, +884,6, +892,2, +898, +926,18, +1036,12, +1061, +1159,24.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- c2ad4138d: discard merge result from delivery. Read individual source commits only; never replay this integration.

#### 3b8435b65 — selective salvage

CLOSE-02: HTTP composed/member inspection route wiring only, if reused by the bounded owner. No SDK/CLI/MCP projections and no Postgres execution reads.

- crates/wyrd/wyrd-server/src/components/verification/routes.rs: +5, +22,4, +52, +795,58.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- 8050856a7: discard merge result from delivery. Read individual source commits only; never replay this integration.

#### 175cef55a — selective salvage

CLOSE-02: verifier_ref shape, result/input writer propagation and accepted exact-ref pins only. No new SQL read to hydrate result labels.

- crates/vala/vala-bifrost-redux/src/tables/fields.rs: +61,16.
- crates/vala/vala-bifrost-redux/src/tables/mod.rs: +1419, +1806, +1973.
- crates/vala/vala-bifrost-redux/src/tables/staged.rs: +14, +16, +38,2, +58, +74,11, +93,5, +281,27, +484,48.
- crates/vala/vala-bifrost-redux/src/tables/verification/execution_inputs.rs: +11, +38,4, +44,3, +68.
- crates/vala/vala-bifrost-redux/src/tables/verification/mod.rs: +24.
- crates/vala/vala-bifrost-redux/src/tables/verification/results.rs: +8,2, +29,2, +56.
- crates/wyrd/wyrd-server/src/components/github/pull_requests.rs: +782.
- crates/wyrd/wyrd-server/src/components/verification/service.rs: +918, +950, +1040,0, +1046.
- crates/wyrd/wyrd-server/src/scribe_outbox.rs: +2648, +2653, +2852.
- crates/wyrd/wyrd-server/src/verification/groups.rs: +286.
- crates/wyrd/wyrd-server/src/verification/results.rs: +31, +38, +237,5, +378,5, +388, +446, +613,14, +701,2, +714, +718,2, +721, +737, +893,61.
- crates/wyrd/wyrd-server/src/verification/runner.rs: +270, +285,15, +637, +677,2.
- crates/wyrd/wyrd-server/src/verification/scheduler.rs: +553.
- crates/wyrd/wyrd-server/src/verification/state.rs: +494.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions.rs: +38, +213,2, +278,2, +1466,3, +1543,3, +2454,5, +2474, +2503, +2729,5, +3933,4, +3965,4, +4107,37.
- crates/wyrd/wyrd-sql/src/queries/verifier_executions/pull_requests.rs: +34, +41, +79,2, +413,3, +510,4, +567,5.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### c0656a7c5 — selective salvage

CLOSE-02: label discovery consumes retained verifier_ref only. UI lifecycle SQL/review-set work not adopted.

- crates/wyrd/wyrd-server/wyrd-ui/src/lib/verify-host.ts: +14.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### 0ce2116de — selective salvage

CLOSE-02: bounded member request/continuation and response rendering only. No MCP adapter/generated catalog transplant; no unrelated selection state changes.

- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/VerificationExecution.svelte: +594, +597,3, +601, +606,4.
- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/contract.ts: +97,2, +139.
- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/execution.ts: +4,2, +8, +28,2, +62,3, +80,2, +92,3, +103,5, +111,9, +121,0, +123,17, +143,43, +187, +189.
- crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/node.ts: +113,4.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.

#### a65c4c49c — discard

CLOSE-02: no production hunk adopted; its hour-slack query is replaced by E0. Existing behavior fixtures may be rewritten in core, not ported as proof.


Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- a73ac5712: discard merge result from delivery. Read individual source commits only; never replay this integration.
- c7ea48677: discard merge result from delivery. Read individual source commits only; never replay this integration.
- 9b80c03e7: discard from delivery. Not adopted: broad SYSTEM-principal plumbing changes are not a viewer-authorized page fix; Q5 governs the core correction.
- bf586fd14: discard from delivery. Not adopted: feature-by-position CASE projection and unbounded history lower end are replaced by D2 typed output decoding.

#### 74f5ecde0 — selective salvage

CLOSE-02: canonical recorded CardRef owner/schema/producer, excluding generated artifacts; regenerate them later.

- crates/vala/vala-bifrost-redux/src/tables/fields.rs: +17, +62,3, +69.
- crates/wyrd-spec/src/reference.rs: +415,22.
- crates/wyrd/wyrd-server/src/verification/results.rs: +613,2, +616,5.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- f7e296462: discard from delivery. Test/evidence-only or stale remediation: preserve historical record, write candidate-bound behavior evidence in core.
- a5c8be496: discard from delivery. Test/evidence-only or stale remediation: preserve historical record, write candidate-bound behavior evidence in core.
- 05c931ca3: discard merge result from delivery. Read individual source commits only; never replay this integration.

### task/wyrd-ui-refresh/UIPERF-PRINCIPALS

- 4c3c34bde: discard merge result from delivery. Read individual source commits only; never replay this integration.

#### afdca2754 — selective salvage

CLOSE-13: compact counts, redacted bounded issuer/Operator/platform directories and HTTP/UI consumers only. Exclude broad client projections, new mutable state, account grant JSON and correlated Roles counts. Port count query without manual TenantConn tenant predicates.

- crates/wyrd-spec/src/auth/platform_identity.rs: +241,22.
- crates/wyrd-spec/src/auth/tenant_admin.rs: +6, +114,38.
- crates/wyrd-spec/src/operator_connection.rs: +513,31.
- crates/wyrd/wyrd-server/src/components/operators/routes.rs: +10,2, +19,2, +99,2, +103,2, +108, +110,3, +123,5, +131,8, +140,3.
- crates/wyrd/wyrd-server/src/components/operators/service.rs: +15, +32,4, +154,2, +158,3, +164,9, +184,2, +189,8.
- crates/wyrd/wyrd-server/src/components/platform/identity.rs: +15,2, +36,2, +49, +60, +696,3, +711, +713, +715,2, +724, +728, +730,7, +747,26.
- crates/wyrd/wyrd-server/src/components/platform/provisioning.rs: +45, +570,2, +584,2, +589,29, +620.
- crates/wyrd/wyrd-server/src/components/platform/routes.rs: +16,2, +29, +313, +321, +323, +325,2, +333, +337, +339,7, +347, +353,22.
- crates/wyrd/wyrd-server/src/components/platform/social.rs: +25,2, +35, +53, +125,69.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/+page.server.ts: +2,0, +13,9, +23,3, +28, +30,4.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/admins/+page.server.ts: +6,8.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/admins/+page.svelte: +33.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/workspaces/+page.server.ts: +8,8.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/platform/ui/workspaces/+page.svelte: +44.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/+layout.server.ts: +6,3, +13,3.
- crates/wyrd/wyrd-sql/src/queries/auth/trusted_issuers.rs: +12, +22,27, +157,24.
- crates/wyrd/wyrd-sql/src/queries/operator_connections.rs: +47,3, +53,7, +173,2, +180,2, +184,2.
- crates/wyrd/wyrd-sql/src/queries/platform/principals.rs: +205,29.
- crates/wyrd/wyrd-sql/src/queries/platform/tenants.rs: +75,43.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- 17c4adf8c: discard merge result from delivery. Read individual source commits only; never replay this integration.
- f6b6edfb8: discard from delivery. Not adopted: client-surface expansion, generated artifacts or historical evidence; HTTP/UI-only ruling supersedes the extra projections.
- aa63b3396: discard merge result from delivery. Read individual source commits only; never replay this integration.

#### bf52bb058 — selective salvage

CLOSE-13: ACCESS_COUNTS_SQL scalar counts, bounded/redacted issuer settings and summary HTTP/UI use only; discard PRINCIPAL_ACCESS_SQL/grants JSON, clients and evidence. Adapt scalar aggregate into two plain section reads if independent Role total is packed.

- crates/wyrd/wyrd-server/src/components/platform/identity.rs: +37,2, +723,5.
- crates/wyrd/wyrd-server/src/components/platform/provisioning.rs: +603,3.
- crates/wyrd/wyrd-server/src/components/platform/routes.rs: +333,5.
- crates/wyrd/wyrd-server/src/components/platform/social.rs: +26,2.
- crates/wyrd/wyrd-server/src/components/principals/access.rs: +17,5, +27,5, +134,3.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/people/+page.server.ts: +13, +15, +18.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/people/+page.svelte: +25, +66.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/secrets/+page.server.ts: +38, +134, +167.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/service-accounts/+page.server.ts: +12, +14, +17.
- crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/service-accounts/+page.svelte: +19, +39.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- d951862ab: discard merge result from delivery. Read individual source commits only; never replay this integration.

#### c842f26c9 — selective salvage

CLOSE-13: redacted ViewRow/view_columns projection and bounded Operator page only; Roles correlated count changes not adopted.

- crates/wyrd/wyrd-server/src/components/admin/routes.rs: +2345,3, +2353, +2416,7.
- crates/wyrd/wyrd-server/src/components/operators/service.rs: +186, +190,2.
- crates/wyrd/wyrd-sql/src/queries/operator_connections.rs: +26,9, +37, +57, +60, +182,2, +191,2, +197, +267, +269, +279,0, +286,2, +292, +300,29, +330, +346,10.

Ranges identify the candidate source hunks in this commit. The symbol/behavior restriction above is narrower and wins within a mixed hunk; every other statement is excluded. These are port instructions, not approval of the whole file.
- da10ca665: discard from delivery. Not adopted: client-surface expansion, generated artifacts or historical evidence; HTTP/UI-only ruling supersedes the extra projections.
- 636ddbdd4: discard from delivery. Not adopted: client-surface expansion, generated artifacts or historical evidence; HTTP/UI-only ruling supersedes the extra projections.
- f66167adf: discard from delivery. Not adopted: client-surface expansion, generated artifacts or historical evidence; HTTP/UI-only ruling supersedes the extra projections.

### PR-REVIEWS uncommitted FIND-8

Selective salvage into CLOSE-01: migration 20261127000000_pull_request_handoff_acknowledged.sql, pr_handoff_acknowledged_at, verifier_executions_pull_request_unacknowledged partial index, ACKNOWLEDGE_SQL, unacknowledged recovery enumeration and hand_off post-commit acknowledgment. Source: PR-REVIEWS working diff, Q/verifier_executions/pull_requests.rs:104 onward; migration's full text. Keep recovery independent of current/deactivated state. Port tests for interrupted generation ACK, input ACK, activation, refused/superseded/closed/access-loss generations. Correct the backfill's cross-row generation lookup to include tenant identity at its operator boundary; do not assume generation uniqueness substitutes for tenancy. Do not copy clock-slack queries or pre-commit Scribe waits.

The uncommitted files are architecture/bifrost-design.md, S/components/github/pull_requests.rs, S/../tests/integration/pg_github_pull_requests.rs, Q/verifier_executions.rs and Q/verifier_executions/pull_requests.rs, plus the untracked migration. Port only the handoff-acknowledgment behavior, not the whole working diff or an unrelated architecture rewrite. Existing documentation is updated at its owner after code is verified. No claim that half-finished tests pass.

### PRINCIPALS half merge

P7 recommends no operation on the worktree. Verified branch f66167adf; MERGE_HEAD 2c5a3c6d1. Unresolved files: crates/wyrd-spec/examples/gen_schemas.rs; S/components/principals/access.rs; crates/wyrd/wyrd-server/tests/integration/pg_principal_roles.rs; H/ui-pages.test.ts; R/t/[tenantKey]/settings/(admin)/+layout.server.ts; its secrets/+page.server.ts and secrets/+page.svelte; Q/auth/mod.rs; Q/auth/principal_directory.rs. The remaining staged merge is not a source to salvage: it mixes unrelated integrated files. Read the committed source named above and port only approved hunks. Do not finish or abort the merge as a prerequisite. No other worktree state is changed.
