# Deletions and behavior salvage

Historical removal candidates, not executable instructions. Later approved
[page owners](../closeout-001-sql/README.md) and
[branch disposition](../closeout-001-disposition.md) supersede this list,
including its member-API and PR-history acknowledgment proposals. Preserve the
defect evidence; do not reintroduce rejected machinery from these prescriptions.

Proposed deletions only; nothing is deleted by this design pass. Core citations are change/wyrd-ui-refresh at bce7e1c5a. UI-relative paths start at crates/wyrd/wyrd-server/wyrd-ui. Delete only the named function/protocol/assertion, preserving unrelated behavior in the same file. Implementation uses the literal SQL and acceptance in its owning task.

## Core code

| Core boundary | Replacement and task |
|---|---|
| packages/ui/src/lib/observe.ts:1247-1253 rootsOf; Binds.roots at :145 only for Overview; ROOT_P at :1257; Overview trace-membership join :1319-1329. | Plain Overview root population; CLOSE-2. |
| packages/ui/src/lib/observe.ts:1287-1304 keyed/perService, selected CASE at :1300,1319,1321; :1313-1314 grouping sets; :1390-1443 flagged/pooled row splitting, choices/coverage derived from capped display rows. | One query per Overview panel, scalar, selector and coverage; CLOSE-2. |
| crates/wyrd/wyrd-sql/src/queries/cards/field_resolver.rs:11-13,21,63-66 name_version docs/entry/mapping; :125 name_version_in_compiles_to_one_bound_array test. packages/ui/src/lib/observe.ts:1210-1220 MAX_FILTER_BYTES/FILTER_FRAME and :1459-1485 greedy identity/filter paging callers. | One exact-ref cards.lookup for displayed Services; CLOSE-2. |
| src/routes/t/[tenantKey]/+page.server.ts:48-57 Service Map/family local semver selection and :80 complete-family claim from partial list. | Latest readable stable Service family query plus independent count; CLOSE-3. |
| packages/ui/src/lib/cards.ts:53-55 VERSION_PAGES, readVersions :75-94 multi-page preload and sort; loadVersionDiff :430-435 local predecessor fallback that searches that capped list. | One semantic registry page and strict predecessor; CLOSE-3. |
| src/lib/overview.ts:68 DETAIL; :140-162 sets/wanted/flags builder, :166-188 mixed verification decoder, obsolete Verification mixed-shape result fields. | Separate workload/subject/binding verification panels; CLOSE-3. |
| src/lib/overview.ts:217-232 activity whole/bucket grouping/decoder; :251-259 observed whole/bucket grouping/decoder. | Separate activity/observed scalar and timeline; CLOSE-3. |
| src/lib/overview.ts:317-320 subject/whole span shape; :327-383 marker-usage and four-group Gateway shape/decoder. | Declared-component grouping and whole-Service Signals, independent Gateway panels; CLOSE-3. |
| src/routes/t/[tenantKey]/cards/detail/ServiceOverview.svelte:148-153 this Service and other subject rows, plus only the recordedBy/byUid reconstruction used exclusively for them. | Declared component rows plus no component; preserve declaration graph; CLOSE-3. |
| src/lib/overview.ts:402-411 within, UNION source tags/null padding/of(source). | Independent Model span/log/metric summaries; CLOSE-3. |
| src/lib/subject-host.ts:37-49 baselineReaders cursor-exhaustion loop; :64-69 all-reader accumulation; src/lib/overview.ts:464-475 chunk fan-out/global sort/slice; driftQuery :444-445 LIKE and defending comment. | One reader page and latest-per-check/selected drift history; keep typed report decode; CLOSE-3. |
| src/lib/overview.ts:520-527 nameVerifiers result-label registry listing; src/lib/subject-host.ts:75-78 unnamed-result label lookup and Home actions label listing at src/routes/t/[tenantKey]/+page.server.ts:88-97. | Immutable verifier_ref labels, preserving independently authorized definition navigation; CLOSE-1/CLOSE-3. |
| packages/ui/src/lib/observe.ts:236-286 statQueries synthetic populations, s-index/m-index columns, wholeRows splitting; :316-369 facetsQuery grouping/typed f-index/rank/ facetValues; :1098-1120 packed trace summary representation. | One scalar/timeline per stat and one facet query; preserve exact executed SQL; CLOSE-2. |
| packages/ui/src/lib/plot.ts:43-75 timeSeries sum/rank/tail fold and sorting; :103 redundant point sorting in recordedSeries. | Render-only recordedSeries grouping; chart-specific other stays local; CLOSE-2. |
| packages/ui/src/lib/observe.ts:601-630 dynamic mixed metric-summary protocol, :711-723 repeated-summary dedup, :825-845 histogram cross-panel intermediates, :849-885 Tally/Group/bucketPercentile analytics and :923-987 histogramWindows reduction. | Plain scalar/delta metric SQL and raw browsing under explicit proposal disposition; no server metric functions; CLOSE-2. |
| packages/ui/src/lib/schemas.ts:263-285 SINCE slack, UI EXECUTIONS lifecycle relation and stale JSON PR projections; packages/ui/src/lib/observe.ts:1552-1585,1606-1652 verifyDiscoveryQueries/discoveryRows facet/index multiplexing. | Plain Verify lifecycle/checkpoint joins and separate facets/charts; no new projection API; CLOSE-2. |
| packages/ui/src/lib/execution.ts:87 MEMBER_READS and :234-237 per-member inspections; :103-110 identity queries/slack history SQL replaced at their owner. | Existing bounded member summary reader and consumer; retain selected details/publications; CLOSE-1/CLOSE-2. |
| packages/ui/src/lib/observe.ts:1723 REVIEW_SET_ROWS, :1725-1732 REVIEW_SETS_OF/REVIEW_SETS/REVIEW_MEMBERS/REVIEW_SET, :1739-1745 reviewSets Map, :1773-1776 guessed millisecond member bounds. | Frozen-table history/current/pin/member page; preserve honest missing-evidence states; CLOSE-2. |
| packages/ui/src/lib/observe.ts:1860-1865 waterfall no-ceiling SQL; :1879-1891 span detail no-ceiling SQL. | SQL ceiling+1, trusted lifetime or approved identity-only exception; CLOSE-2. |
| src/lib/service-charts.ts:70-75 cost cast/NULL usage marker, :95-104 all-metric-name query, :148-158 metricCharts splitting, :161-175 costTotal Number reduction; :85-86 source-tag UNION chart if coupling independent span/log panels. | Paged metric identities/panels; independent token/currency queries and SQL money totals; retain Custom metrics; CLOSE-3. |
| src/lib/gateway.ts:68-93 grouping/marker read, :156-180 set decoder and maps required only for shape flags. | Independent Gateway call/cost/token/latency/model queries; CLOSE-3. |
| crates/wyrd/wyrd-sql/src/queries/gateway.rs:246-264 DEPLOYMENTS_VIEW_SQL JSON envelope, :268-288 CONTROLS_VIEW_SQL envelope, :327-399 PRICING_VIEW_SQL recursive key walk/nested page/history; crates/wyrd/wyrd-server/src/components/gateway/service/views.rs:91-125 envelope-only StoredDeploymentState/StoredModel/StoredHistory decoding. | Typed deployment/policy/pricing sections, preserving in-force prices and admission caches; CLOSE-3. |
| crates/wyrd/wyrd-server/src/components/rum/sql.rs:107-151 RumSql::performance conditional section key, view/resource/vital multiplexing and place rank. crates/wyrd/wyrd-sql/src/queries/rum.rs:144-175 RumApplicationListed.selected and application_page selected/page UNION. | Four independent RUM performance panels and selector/exact application reads; CLOSE-3. |
| crates/wyrd/wyrd-sql/src/queries/auth/principal_directory.rs:50-75 assignable_principals_sql correlated role JSON; :25-27 correlated first-issuer lookup; crates/wyrd/wyrd-sql/src/queries/auth/roles.rs:58-71 LIST_ROLES_SQL correlated per-role count. | Bounded principal page, batched labels/assignments and grouped Role holders; CLOSE-3. |
| crates/wyrd/wyrd-sql/src/queries/cards/lookup.rs:378-381 version arrays; :439-442 synthetic counted empty-row join; CountedRow/null page decoding :444-460. | Repository collection and independent total with reach/readiness/visibility intact; CLOSE-3. |
| crates/wyrd/wyrd-sql/src/queries/analytics.rs:597-621 ASSET_QUERY_SQL opened discriminator/UNION and opened decoder; :526-546 unbounded revision/reference reads. | Existing exact asset/dependency owners, paged revisions/references; retain indexed optional-predicate builder; CLOSE-3. |
| crates/wyrd/wyrd-server/src/components/usage/service.rs:269-275 SystemReadAuthority for viewer reports; its SYSTEM-only read documentation :238-240. | Viewer-bound Usage report, unchanged accounting DISTINCT and internal writer; CLOSE-3. |
| crates/wyrd/wyrd-server/src/components/verification/service/inspection.rs:538, retained queue execution_status read and transaction dependency. | Existing InputResolver retained Bifrost path, preserving parent authorization and mutation coordination; CLOSE-1. |
| crates/wyrd/wyrd-sql/src/queries/rum.rs:144, RumApplicationListed.selected/application_page UNION. | Independent redacted selector/exact app reads; CLOSE-3. |

## Tests and fixtures

| Assertion/fixture boundary to rewrite | Observable replacement and task |
|---|---|
| src/lib/ui-pages.test.ts:989-997 GROUPING SETS and six-CTE regex; facet-index CASE/rank assertions. | Lifecycle/direct/selected-result, Failed/Repository filters, denied source and 14-read Verify ceiling; CLOSE-2. |
| src/lib/ui-pages.test.ts:1159 supporting() recognizes grouping SQL. src/lib/ui-pages.integration.test.ts:99 grouped detection. | Actual homogeneous panel results; hold one panel and observe independent rendering; CLOSE-2/CLOSE-3. |
| src/lib/ui-pages.test.ts:2023-2035 exact [5,1], five-read count and name_version filter literal. | Root Service ownership, selection WHERE, exact descriptions and fixed Overview ceiling; CLOSE-2. |
| src/lib/ui-library.test.ts:271 grouping-facet SQL fixture, :308 GROUPING SETS expectation; :1546-1557 scalar/timeline packing literals. | Unequal populations and correct scalar/timeline/facet outputs; bound values and fixed counts; CLOSE-2. |
| src/lib/ui-library.test.ts:1504-1516 whole trace SQL string equality. | Child-matching trace, batched counts and full identity evidence; delete string equality only; CLOSE-2. |
| src/lib/gateway.test.ts:119-129 marker rows, one scan, GROUPING SETS and CASE-percentile literal. | No/multiple usage entries, call count once, exact percentiles and separate currencies; CLOSE-3. |
| crates/wyrd/wyrd-server/src/components/rum/sql.rs:162-200 every_read_is_few_pruned_bounded_statements one-statement promise; crates/wyrd/wyrd-sql/src/queries/rum.rs:566 selected/page one-statement assertion. | Latest-per-view p75/support/sampling, application permissions and independent queries; CLOSE-3. |
| src/lib/ui-pages.test.ts:2617 isActivity grouping signature; :2638 held whole-range signature. src/lib/ui-fixtures.ts:407 facetsFor grouping parser, :434 wholeFor parser, :451-452 dispatch and :920 Overview grouping detector. | Ordinary typed fixtures for each query; preserve held-response/independent scheduling behavior; CLOSE-2/CLOSE-3. |
| src/lib/ui-library.test.ts:351-386 generic sum/fold/rank assertions; src/lib/ui-pages.test.ts:367-448 bucketPercentile/histogramWindows assertions and imports :14-16; src/lib/ui-library.test.ts:103,1955 histogramWindows import/use. src/lib/service-charts.test.ts:3,37-42 metricCharts/costTotal assertions are owned by CLOSE-3. | Rendered points unchanged and exact producing dataset; metric-limit disposition tested explicitly; CLOSE-2. Cost/identity paging behavior; CLOSE-3. |

Do not delete semantic fixtures merely because they formerly arrived as packed rows. In particular preserve selected/orphan/direct results, integer precision where promised, metric unsupported-state handling, meaningful trace membership, pricing currency and inherited-grant scenarios. Delete obsolete math implementation assertions after the maintainer disposes of the metric limitation; do not claim a lost derived view is preserved.

## Superseded records and packet sections

CLOSE-1 marks these historical/replaced, without deleting history or claiming an unadopted branch fixed: review/ui-performance-audit/TASK-001.md through TASK-009.md and UNOWNED.md; TASK-002's grouped read/name_version sections; TASK-001 subject/version read tables; TASK-003 all-name metric read table; TASK-005 one-scan Gateway table; TASK-008 one-statement RUM table; UIPERF-UNOWNED affected read tables. Their behavioral requirements remain unless explicitly revised. Source: design/closeout.md, task-packet and review rulings.

Replace implementation-plan.md:544's one joined Bifrost query clause and its hard-rule combined-scan prescription. Mark open review/uiperf-001-r1, uiperf-002-r1, uiperf-verify-r1, uiperf-principals-r2 and PR-REVIEWS review/uiperf-pr-reviews-m1 candidate findings historical; carry verified behavior defects to these three tasks. No old review remains a gate on a branch that is not adopted. Preserve the approved PR/storage fixes and scoped grants. Source: STATE.md, Open tasks; implementation-plan.md, PR review generations and Maintainer hard rules.

## Branch salvage by behavior

Every reference below is read-only evidence. Reimplement in core; do not merge, cherry-pick mixed commits, copy files, resolve/abort merges or copy generated artifacts. Listed commits are reference points, not delivery units. Existing branch PASS/evidence is historical; core earns its own proof.

### task/wyrd-ui-refresh/TASK-001, 5993baab6

Discard all later branch implementation. Its family recursion, pageOthers subject paging, repeated inventory pages and prerelease scans are not adopted. Core inventory at packages/ui/src/lib/cards.ts:124 already consumes one cursor. Branch-only audit version/predecessor, replay and subject-paging observations close as not adopted; core version/order and component defects are still fixed in CLOSE-3.

Commit disposition, each discarded: dd70869aa, dfa4d4b62, bc1c37939, 348d3330d, 1030dc5e2, acad25fe4, 8591d4abb, f87aa4696, 8c85cbb2b, b252f456a, b48a122d2, d63c6f97b, 48657fa6f, 7f2c52ced, 5993baab6. Reference symbols: branch packages/ui/src/lib/cards.ts::readVersions/loadInventory, queries/cards/list.rs predecessor query, src/lib/overview.ts::pageOthers/ServiceSubjects. The whole-file alternatives are superseded by core's simpler owners.

### task/wyrd-ui-refresh/TASK-002, 9aec7b437

| Reference commit | Behavior to deliver fresh; files/symbols | Exclude | Task |
|---|---|---|---|
| bf04f2c1d | Decorate only displayed exact Service refs via existing executor cards.lookup, include_inbound false; packages/ui/src/lib/observe.ts::loadOverview. | Missing lookupCards helper import, name_version batching, root dedup, CASE flags and packed Overview SQL. | CLOSE-2 |

Discard each other branch commit: de1713131, 979133ed1, 790f67e18 (child-entry populations/dedup/packing); 20f19d1d5, 15aa522e8, 9aec7b437 (merge results, not source behavior). Its stopped worktree edits are not additional approved salvage. Source: branch git log and STATE.md, TASK-002.

### task/wyrd-ui-refresh/UIPERF-PR-REVIEWS, b73be90b1

| Reference commit | Behavior to deliver fresh; branch files/symbols | Exclude | Task |
|---|---|---|---|
| a1a62551f | One protected generation row with typed frozen members/source pins; tables/github/pull_request_reviews.rs::PullRequestReviewsTable, components/github/pull_requests.rs::hand_off, scribe_outbox.rs generation frame staging and verifier_executions/pull_requests.rs admission. | Pre-commit waits, UI assembly, broad producer rewrites. | CLOSE-1 |
| ef340bed3 | Register and maintain the github namespace/table; namespaces.rs::BifrostNamespace and Forge's built-in registration. | Old test evidence as proof; unrelated namespace changes. | CLOSE-1 |
| 5f7c51896 | Sorted LIMIT reaches persisted/live sources and stops bounded reads; oracle/analytical.rs, exec.rs, live.rs sorted-limit planning/execution. | New query packing or unrelated optimizer framework. | CLOSE-1 |
| cbff231b6 | Exercise sorted LIMIT over thirty retained days; tests/bifrost/oracle/sorted_limit.rs history fixture. | One-query page targets. | CLOSE-1 |
| 04f4b1b9b | Allow the approved fifth sort key and deterministic observed_at/generation ties; catalog/layout.rs validation and PullRequestReviewsTable layout. | Broader layout cap expansion. | CLOSE-1 |
| db7ae8cf5 | Freeze title/full_name/cause at admission and authorize custom-role Repository readers; components/github/pull_requests.rs::hand_off and protected table read-parent binding. | Broader namespace grants or clocks guessed from IDs. | CLOSE-1 |
| 87d8ff51b | Provider host/repository_id identity, complete history cursor and exact generation pin; schemas.ts review inputs, repositories-host.ts and repositories/[name]/pulls/[number] routes. | reviewRead packed SQL, SET_OUT/current tags, nested whole-member output; branch audit packing not adopted. | CLOSE-2 |
| d3ccdb82e | Every retained generation reachable by paging and exact pin; ui-library.integration.test.ts PR history scenario. | SQL spelling and one-statement assertions. | CLOSE-2 |
| 90ceacbc9 | Frozen admission fixture facts in sorted_limit.rs. | Historical results as current proof. | CLOSE-1 |
| a85e4861d | Footer-free planning with cancellation/pruning; oracle/exec.rs scan planning and published/distributed tests. | Weakened cancellation assertions. | CLOSE-1 |
| e7f27ab4d | Native StatementCapture hook and two-size retained-generation scenario; wyrd-testing/src/statements.rs and server.rs, native-testing/src/lib.rs, ui-review-budget.integration.test.ts. | Exactly-one-query promise and copied generated declarations. | CLOSE-1/CLOSE-2 |
| b73be90b1 | Published files newest first in every session; oracle/analytical.rs, live.rs and session.rs::OracleSessionTemplate; exec.rs regression. | Page-query code or unrelated cache redesign. | CLOSE-1 |

All committed references above are behavior salvage; everything outside the named behavior is discarded from delivery. The table's eight approved deviation fixes remain kept; the old packed page does not.

Uncommitted handoff reference: ../wyrd-ui-refresh-UIPERF-PR-REVIEWS, migration 20261127000000_pull_request_handoff_acknowledged.sql; components/github/pull_requests.rs::hand_off; queries/verifier_executions/pull_requests.rs::ACKNOWLEDGE_SQL and unacknowledged-generation enumeration; verifier_executions.rs; pg_github_pull_requests.rs interruption cases. Deliver post-commit acknowledgment/recovery with the partial index in CLOSE-1. Exclude waits inside admission, unrelated architecture edits and half-finished proof. Correct backfill NOT EXISTS tenant correlation explicitly. Nothing is copied by working-diff range.

### task/wyrd-ui-refresh/UIPERF-VERIFY, 05c931ca3

| Reference commit | Behavior to deliver fresh; branch files/symbols | Exclude | Task |
|---|---|---|---|
| 898907b00 | Bounded MemberPage/GroupMember contract and InputResolver::members over the selected frozen source set; wyrd-spec/src/verification/execution.rs and verification/inputs.rs. | ReviewSets, old PR routes, candidate scanning, SYSTEM reads, PostgreSQL history and clock-slack queries. | CLOSE-1 |
| 3b8435b65 | Existing HTTP member inspection wiring; components/verification/routes.rs composed/member handlers. | SDK/CLI/MCP projections and queue reads. | CLOSE-1 |
| 175cef55a | Record immutable verifier_ref in input/result writers; tables/fields.rs, tables/staged.rs, verification/{execution_inputs,results}.rs; ResultPayloadBuilder and accepted submission/runner paths. | New label hydration reads and unrelated lifecycle rewrites. | CLOSE-1 |
| c0656a7c5 | Label discovery consumes recorded refs; src/lib/verify-host.ts. | UI lifecycle packing and review sets. | CLOSE-2 |
| 0ce2116de | Bounded member request/continuation/rendering; execution.ts, contract.ts, node.ts and VerificationExecution.svelte. | MCP/generated catalog expansion and unrelated selection changes. | CLOSE-2 |
| 74f5ecde0 | Canonical recorded CardRef shape/schema; wyrd-spec/src/reference.rs, tables/fields.rs and ResultPayloadBuilder. | Generated artifacts and extra public surfaces. | CLOSE-1 |

Discard each merge result: 378cc6b16, c2ad4138d, 8050856a7, a73ac5712, c7ea48677, 05c931ca3. Discard each stale test/evidence-only commit: 792b9043e, f7e296462, a5c8be496. Discard a65c4c49c (hour-slack production query), 9b80c03e7 (SYSTEM-principal expansion), bf586fd14 (feature-position CASE/unbounded drift lower range). Their useful behavioral scenarios can be rewritten against core; their candidate verdicts are not adopted.

### task/wyrd-ui-refresh/UIPERF-PRINCIPALS, f66167adf

| Reference commit | Behavior to deliver fresh; branch files/symbols | Exclude | Task |
|---|---|---|---|
| afdca2754 | Compact counts; bounded/redacted issuer, Operator and platform directories; queries/auth/trusted_issuers.rs listing, queries/operator_connections.rs view_columns and components/platform directory HTTP/UI consumers. | Client-surface expansion, grant JSON, mutable state and correlated Role counts. | CLOSE-3 |
| bf52bb058 | ACCESS_COUNTS_SQL scalar summaries and secret-bearing issuer filter; queries/auth/principal_directory.rs, components/principals/access.rs and Settings loaders. | PRINCIPAL_ACCESS_SQL/all-grants JSON, manual TenantConn tenant predicates, clients and historical proof. | CLOSE-3 |
| c842f26c9 | ViewRow/view_columns redaction and bounded Operator page; queries/operator_connections.rs and components/operators/service.rs. | Correlated Role count changes or sealed-secret selection. | CLOSE-3 |

Discard each merge result: 4c3c34bde, 17c4adf8c, aa63b3396, d951862ab. Discard f6b6edfb8, da10ca665, 636ddbdd4 and f66167adf: extra client/generated projections and historical proof are not required for HTTP/UI reads.

Leave the nine-conflict half merge frozen at MERGE_HEAD 2c5a3c6d1, as verified in its index and STATE.md. Do not finish, abort, reset or stash it. No staged/uncommitted merge output is salvage. Its all-grants branch finding is not adopted; core directory/group-count fixes remain CLOSE-3. Later cleanup is a separate maintainer action.

Branch table paths beginning tables/, oracle/ or catalog/ are in crates/vala/vala-bifrost-redux/src/; components/ and verification/ are in crates/wyrd/wyrd-server/src/; queries/ is crates/wyrd/wyrd-sql/src/queries/. UI names use the UI root declared above. The branch named by each section owns every reference in its table. These are file/symbol references, never hunk or line-range port instructions.
