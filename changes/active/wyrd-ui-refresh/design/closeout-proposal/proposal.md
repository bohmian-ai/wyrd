# Wyrd UI refresh closeout

Status: exploring

## Problem

The core checkout contains all ten tasks, but its packed queries make independent panels difficult to reason about and sometimes produce the wrong population. Overview joins roots through trace membership, Home chooses Service families from 200 versions, and Data exhausts all baseline-reader pages. Verified: change/wyrd-ui-refresh, L/observe.ts:1247-1329; R/t/[tenantKey]/+page.server.ts:48-57; H/subject-host.ts:37-49. Path abbreviations are defined in findings-disposition.md.

## Desired outcome

Each page matches its mock. Each panel uses plain parameterized SQL, fixed request budgets, ordinary pagination and honest denied/empty states. Filters, figures and Open in Query describe the same population. The maintainer can approve the remaining decisions individually and release one task at a time. Authority: design/closeout.md, A1-A6, D1, Q1, Q3-Q5.

## Constraints and non-goals

One core worktree, change/wyrd-ui-refresh, initially bce7e1c5a. No old task branch is finished or merged. Salvage means port only named source hunks. No per-task worktrees, automatic commits, new framework or durable execution table. Today's work writes only this directory; no builds, tests, EXPLAIN, browser sign-off or Git state mutations were performed. Authority: current hard-limit and working-model rulings.

Settled, not reopened: A1-A6; D1 root attribution; delete span dedup, name_version and selected; Q3 declared components plus no component; Q1 outputs contain drift detail; Q4 SQL/server metrics math; Q5 viewer grants; HTTP/UI scope for UIPERF reads; outbound-only Card reads; PR table, eight deviation fixes, Oracle fixes and post-commit handoff acknowledgment. Authority: design/closeout.md, Decisions and alternatives; implementation-plan.md, Maintainer rulings.

## Proposed implementation

### (1) Next steps

1. Maintainer: rule on P1-P12 individually below.
2. Maintainer: finalize this design with those dispositions; keep exploring while a material decision remains.
3. Maintainer: request and approve the revised specification, preserving settled rulings and adding only approved choices.
4. Maintainer: approve the corresponding proposed CLOSE packets after that specification update.
5. Maintainer: release CLOSE-00 in this core checkout.
6. Implementer: implement the released task and narrow verification here; return its immutable candidate and evidence. Do not launch review.
7. Maintainer: initiate task review against the mock and plain SQL. After the second FIX_REQUIRED, stop and decide the design correction.
8. Maintainer: release the next task after its prerequisites pass. Repeat steps 6-8 in the sequence below; never merge an old branch.
9. Implementer: execute CLOSE-16's integrated checks and browser comparison once all page tasks pass.
10. Maintainer: initiate their own wyrd-change-review with explicit base/target identities and integrated evidence.

This replaces the obsolete per-task merge sentence in design/closeout.md, Proposed implementation C, under the current working-model ruling.

Authenticated viewer -> existing HTTP owner -> Bifrost SQL or TenantConn registry/configuration SQL -> typed panel result -> rendering. Filter before pagination; one bounded lookup may decorate an entire page. Never elevate a viewer to SYSTEM for a panel. Authority: architecture/bifrost-design.md, Query authorization; Q5.

PR production stays separate: commit frozen admission, acknowledge the fenced generation row, stage member inputs/refusals, activate runnable members, acknowledge handoff. Recovery replays unacknowledged generations even after supersession. No Scribe wait inside admission's transaction. Authority: implementation-plan.md, PR review generations; PR-REVIEWS S/components/github/pull_requests.rs, hand_off; uncommitted Q/verifier_executions/pull_requests.rs, ACKNOWLEDGE_SQL.

## Evidence and rationale

The audit is input, not authority. findings-disposition.md assesses all 28 findings and seven mock rows. Branch-only findings appear only in BRANCH SALVAGE. Corrections include: Custom metrics exists in the mock; workload_card_uid exists; current_tenant exists but manual tenant predicates violate the SQL directory rule; percentile_cont supports both forms; only a checkpoint-selected queued result is authoritative. Verified: change/wyrd-ui-refresh, M/pages/ServiceCharts.svelte:269-276; B/managed_columns.rs:67-86; crates/wyrd/wyrd-sql/AGENTS.md, Queries; B/verification/results.rs:15-22; Cargo.toml:306 and its pinned datafusion/functions-aggregate/src/percentile_cont.rs:105-122.

The recommendations use conventional bounded collections, per-panel aggregates, keyset paging and server-owned interpretation. Static inspection verifies source and declarations; it does not prove runtime plans or final counts. Every task retains the existing authorization and cancellation owners. Authority: changes/spec-driven-development.md, Scope discipline; architecture/bifrost-design.md, Query authorization.

## Decisions and alternatives

Each item awaits an individual maintainer disposition. The SQL/code identifiers below are in findings-disposition.md. Standard practice is stated as a recommendation, not an additional requirement.

### P1 — Version ordering and predecessor

Journey: next-page versions and Prompt comparison must not omit the semantic predecessor. Verified: change/wyrd-ui-refresh, L/cards.ts:75-94 sorts at most five incomplete pages; Q/cards/list.rs:117 orders by registration; migration 20260601000006_cards.sql:23-32 lacks prerelease precedence.

Recommend approve one registry-owned sortable precedence key, additive migration and family/key index, plus a cursor over precedence and UID. Build metadata does not affect precedence; predecessor is strictly lower precedence. V1-V3 specify the key and queries. The concrete schema choice is a generated stored bytea version_precedence from a new immutable wyrd.semver_precedence(version) function; the function and family/key index require approval together. The existing Rust semver parser supplies comparison fixtures, not a second mutable key writer. Standard practice: semantic ordering at the collection owner. Alternative: explicitly label registration order and remove automatic semantic predecessor, changing the mock journey. Owner: CLOSE-07.

### P2 — Home action detail

Journey: a failure should name the failed requirement and recorded drift feature/score/threshold. Verified: change/wyrd-ui-refresh, M/pages/Home.svelte:24-37 versus R/t/[tenantKey]/+page.svelte:114-116; H/overview.ts:154-180 discards detail.

Recommend a bounded selected-report page at the verification owner, decoding typed judgments once on the server. Output-derived text requires output permission; independently authorized counts remain visible on detail denial. Standard practice: render retained diagnostics without per-row reads. Alternative: explicit counts-only mock deviation. Owner: CLOSE-08, A7.

### P3 — Latest drift checks and selected history

The source is settled: execution_outputs.output, never a new result_features table. The remaining journey decision is how to stop the cursor loop without losing checks. Verified: change/wyrd-ui-refresh, H/subject-host.ts:37-49; H/overview.ts:464-475; M/pages/Data.svelte:61-97.

Recommend one explicit 50-reader page, latest selected report per exact Verifier/binding, then up to 30 history reports for the selected requirement. Model uses the same owner scoped by subject. This revises the older global-newest-30 implementation ruling. Standard practice: latest-per-key plus visible continuation. Alternative: label an events feed and give up the mock's latest-per-check promise. Owner: CLOSE-09, D1-D3.

### P4 — Custom metrics cardinality

Verified: change/wyrd-ui-refresh, M/pages/ServiceCharts.svelte:269-276 already includes Custom metrics and one chart per metric_name. The audit's claim that this region was added is wrong. H/service-charts.ts:95-104 and :148-158 fetch all names and split them.

Recommend keep the region with 12 metric identities per page and one SQL query per displayed metric. Type/unit/temporality separate incompatible meanings. Restore the missing built-in drift chart from outputs under Q1. Standard practice: bounded panel discovery, server math. Alternative: one selected metric at a time, an explicit interaction deviation. Owner: CLOSE-10.

### P5 — Verify execution-row owner

Verified: change/wyrd-ui-refresh, L/schemas.ts:268-285 embeds lifecycle in a UI table string; B/verification/results.rs:15-22 warns about orphan results.

Recommend the existing verification server owner owns E0: direct executions, newest checkpoint by sequence, selected result, homogeneous rows. Approve the bounded HTTP/UI projection contract; no PostgreSQL history, durable table or SDK/CLI/MCP campaign. Keep status events ordered by occurred_at for lifecycle, independently of checkpoint result selection by sequence. Both producers are verified at S/scribe_outbox.rs:645-695 and S/verification/results.rs:458-478. Remove the core read path's queue.execution_status at S/components/verification/service/inspection.rs:538-565 under the settled Bifrost-only history ruling. Standard practice: lifecycle interpretation at its owner. Alternative: run E0 literally from the UI temporarily, retaining lifecycle knowledge there. Owner: CLOSE-02.

### P6 — Verify Failed and Repository

Verified: change/wyrd-ui-refresh, L/schemas.ts:332-337 omits fields shown in verification-workflow-ui mock Verify.svelte:30-31.

Recommend Repository from the trusted subject for pull_request origin, failed IDs from the selected output's requirements, filtered before LIMIT. Deny output-dependent fields/facets without their grant; metadata panels remain independent. PR identity comes from the admitted generation, not guessed input JSON. The pinned Variant functions do not establish array UNNEST. Default: existing server typed decoding of one ordered query capped at 100001 candidates; filter before returning 50 rows, and refuse output-derived totals above 100000 with a narrower-range message. This avoids inventing an engine function. Missing fact for pure SQL: proven Variant-array expansion support. Standard practice: authoritative projection and source-specific denial. Alternative: explicit mock deviation omitting the fields. Owner: CLOSE-02, connected to PR identity in CLOSE-03.

### P7 — PRINCIPALS half merge

Verified: PRINCIPALS index has nine unresolved paths; MERGE_HEAD is 2c5a3c6d1; STATE.md, UIPERF-PRINCIPALS records the same state.

Recommend leave it frozen. Port only approved committed summary/issuer/Operator source hunks and write grouped Role counts in the core checkout. No resolve, abort, stash or merge command is part of a task. Alternative: separately authorize an abort after preserving local edits; it provides no delivery benefit to this model. Owner: CLOSE-13 for salvage; maintainer for later housekeeping.

### P8 — Usage delivery DISTINCT

Verified: change/wyrd-ui-refresh, B/audit/usage_hourly.rs:29-38 explicitly requires counting replayed delivery rows once beyond cleaned receipts; S/components/usage/service.rs:244-248,288-295 implements it. implementation-plan.md, 2026-11-25 proportionality ruling retains it.

Recommend keep DISTINCT on delivery identity and immutable key/value columns at the Usage owner. It implements an explicit table contract, unlike forbidden span dedup. Alternative: change the accounting/storage contract first; unnecessary for closeout. Owner: CLOSE-15. No new replay protocol.

### P9 — Performance subsystem qualifier

Verified: change/wyrd-ui-refresh, H/performance.ts:175-181 uses the enum labels from wyrd-spec/src/platform_telemetry.rs:72-94; S/components/platform/telemetry/traces.rs:590-613 selects traces touching registered subsystem operations.

Recommend keep the qualifier, Memory unfiltered and Overview without a trace panel. This is operator diagnostic trace membership, not Overview Service attribution. Standard practice: contextual diagnostic drill-down. Alternative: all slow traces on every tab, losing section relevance. Owner: CLOSE-15. Test an HTTP root with a Bifrost child; do not guess a dotted scope prefix.

### P10 — Identity-only investigations

Verified: change/wyrd-ui-refresh, L/observe.ts:1860-1865,1879-1891; L/execution.ts:103-110 lack trusted lifetime bounds for some identities.

Recommend full-identity semantics with explicit ceiling+1 SQL and existing byte/deadline ceilings; refuse oversized full traces rather than silently truncate. Use trusted timestamps when supplied. Never infer time from UUID bits or observation slack. Explicitly approve identity-only retained-data reads as time-pruning exceptions; Bloom/file pruning still applies. Standard practice: evidence completeness before artificial time bounds. Alternative: require timestamp-bearing links and refuse identity-only links. Owner: CLOSE-03 and CLOSE-05.

### P11 — Cost legend

Verified: change/wyrd-ui-refresh, H/service-charts.ts:72-75 casts money to DOUBLE and :161-174 sums it in JavaScript. implementation-plan.md, TASK-003 proportionality ruling permits fetched-bucket sums.

Recommend separate exact decimal SQL totals by currency, render strings, show one total only for one currency. This tightens the older allowance to avoid rounding. Standard practice: decimal money, separate currencies. Alternative: retain the approved floating-point bucket sum. Owner: CLOSE-10, G5.

### P12 — Paged saved collections and settings drawers

Verified: change/wyrd-ui-refresh, Q/analytics.rs:526-546 fetches unpaged revisions/references; Q/auth/roles.rs:58-70 counts per role without a page; Q/auth/principal_directory.rs:56-70 serializes all roles per principal.

Recommend 50-row keyset pages, grouped counts for the bounded Role IDs and paged drawer grants. Approve necessary HTTP/UI continuation fields for UIPERF reads; saved analytics retains its existing spec-named surfaces. Standard practice: paginate collections and count holders set-wise. Alternative: explicitly approve unbounded collections, contrary to read budgets. Owners: CLOSE-13 and CLOSE-14.

## Standards conflicts

CLOSE-00 applies settled A1-A5 and D1 at their owners. A6's external preference propagation remains pending, not claimed complete. The audit's manual tenant predicates are removed under crates/wyrd/wyrd-sql/AGENTS.md, Queries. P10 needs an honest identity-only proof exception; P1 and P5/P6/P12 require approval under A6 for schema/public fields. This proposal silently changes no authority.

## Open questions

P1-P12 require explicit dispositions; no recommendation is left as an unspecified design choice. The missing execution fact is measured whole-request SQL/control counts on the final candidates. Default: fixed data budgets below, control/permission counts recorded separately, no unexplained growth. No runtime evidence was fabricated.

## (4) Implementation order and closeout

All tasks run sequentially in the core checkout, one implementer and one maintainer-initiated review at a time. No per-task worktrees or branch merges. Each depends on the preceding task; the table explains actual shared owners as well as the scheduling dependency.

| Task | Dependency and overlap reason |
|---|---|
| CLOSE-00 standards | First; remove contradictory wording. |
| CLOSE-01 PR storage and Oracle | 00; kept engine, table and recovery before consumers. |
| CLOSE-02 Verify | 01; shared input/result schema; establish E0 before PR/drift consumers. |
| CLOSE-03 PR page | 02; E0 and generation table; observe.ts/execution.ts shared. |
| CLOSE-04 Overview | 03; same observe.ts; remove rejected filter machinery. |
| CLOSE-05 Traces and Logs | 04; shared stat/facet/plot owners. |
| CLOSE-06 Metrics | 05; observe.ts and renderer; preserve OTLP semantics. |
| CLOSE-07 registry versions | 06; cards.ts; precedes semantic consumers. |
| CLOSE-08 Home and Service | 07; overview.ts, E0 and registry listing. |
| CLOSE-09 Model and Data | 08; same overview.ts, drift shared owner. |
| CLOSE-10 Service Charts | 09; reuse drift/metrics, service-charts.ts and Chart. |
| CLOSE-11 Gateway | 10; config SQL and Service usage G queries. |
| CLOSE-12 RUM | 11; separate owner, serialized by working-model ruling. |
| CLOSE-13 Settings/principals | 12; selected source salvage, stable Gateway settings seam. |
| CLOSE-14 analytics/repositories | 13; cards/lookup and analytics contracts; stable PR consumer. |
| CLOSE-15 Usage/Performance | 14; viewer correction and explicit keep dispositions. |
| CLOSE-16 integrated closeout | 15; all task evidence on one candidate. |

Final checks: mise run fmt, mise run lints, mise run ui:check, mise run codegen:check, then mise run gate once. Reuse gate journey results; repeat only for a new change/failure. Browser walkthrough compares every mock-backed page in light/dark, narrow/wide, with filters, reload/Back, paging, denied/empty/failure states and Open in Query equality. RUM and expiration use their approved no-mock references. Then the maintainer initiates wyrd-change-review with explicit base/target and acceptance evidence. Command authority: mise.toml:46,55,1233,1519 and gate task; spec.md, Acceptance observations; design/closeout.md, A4 and C Closeout.

## Handoff

These are proposed design and task artifacts, not an integrated-review verdict or permission to implement. proposal.md holds individual decisions; findings-disposition.md holds corrected evidence, SQL/code and budgets; delete-list.md holds core deletions, salvage and superseded records; tasks holds the sequential packets. Finalization and specification approval remain the maintainer's. Authority: changes/spec-driven-development.md, Design to observable proof and Authority.
