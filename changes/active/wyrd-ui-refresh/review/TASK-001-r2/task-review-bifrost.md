# TASK-001 r2 Bifrost boundary review

Candidate: 60d6749aa913f0851a594ed1de86ad44716f1559. Cumulative comparison: 0fcf7c6da to 60d6749aa. Remediation comparison: a997f3a5a to 60d6749aa. Approved spec: revision 4. Scope: closure of the query and attribution findings, the changed analytical callers and their consumers, and the mandatory query audit. Prior validated positive source evidence is carried forward where unchanged. This is behavioral acceptance, not historical TDD ordering review.

Authority read: AGENTS.md; the revised task-review skill and TESTING.md, implementation-execution.md and spec-driven-development.md from the maintainer's wyrd-ui-refresh worktree; current UI skill; spec REQ-001/002/003/004/030; task scenario evidence; implementation-plan Orchestrator decisions, standing mock rulings and hard rule 2; architecture/wyrd-design.md binding occurrence definition; bifrost-design.md physical tenant identity; security-posture visibility rules; maintainer-style guidance. No nested server AGENTS.md exists. Source navigation began with CodeGraph.

## Prior closure

| Finding | Source and proof checked | Boundary result |
|---|---|---|
| FIND-TASK-001-1 | service-host.ts:128–159 scopes the one verification read by selected workload and subjects and requests distinct verifier/subject occurrence sets. overview.ts:125–189 retains those sets; ServiceOverview supplies exact verifier/subject/workload filters. The Service browser journey creates assistant-twin, reuses the exact component and Verifier, compares distinct recorded occurrence oracles, and checks both destination filters. | Closed |
| FIND-TASK-001-2 | readServiceTelemetry returns separate span/log/Gateway outcomes; ServiceOverview and ServiceDeclared consume the successful source independently. ui-pages.test.ts:1781–1852 refuses only logs and asserts real loader projection plus rendered span/Gateway values and source-local refusal. Existing real-browser denied coverage remains valid. | Closed |
| FIND-TASK-001-3 | overview.ts:449–452 excludes outputs without a drift key before ordering/limiting, retaining both join-side time bounds. The Model browser journey records 31 ordinary results, verifies their count against the real server, and still renders the prior drift report. The text predicate is not a general typed-path predicate, but no supported current output shape falsifying this corrected scenario was established; speculative arbitrary JSON is not retained as a defect. | Closed for validated original defect |
| FIND-TASK-001-4 | SubjectOverview retains verifier/requirement identities and latest per-check reports. The focused component test interleaves two checks and differing windows/verdicts/thresholds, asserting both latest reports. | Closed |
| FIND-TASK-001-5 | overview.ts:500–507 performs one filtered Verifier listing for distinct requested UIDs, with no UID fallback. ui-pages.test.ts:1732–1742 covers truncated and refused listings and asserts exactly one operation. | Closed; new owner-context fan-out is separately reported below |
| FIND-TASK-001-6 | readServiceTelemetry:328–337 scans Gateway once, collapses usage entries per call in SQL and emits subject/whole/currency grouping sets. gatewayUse decodes totals without summing them in TypeScript. Home starts verification/activity after the Service listing without waiting for inventory/Observe. The executor hold/release assertion proves this dependency ordering. The real Bifrost integration case asserts four calls, 24 tokens, separate EUR/USD amounts, multiple usage entries and an unmetered call. | Closed |
| FIND-TASK-001-7 | All four overview percentile sites now use exact percentile_cont, including root-only Service p95. The real Bifrost integration case uses 20 durations from 1 to 20 ms and asserts interpolated p95 19.05 ms. | Closed |
| FIND-TASK-001-10 query boundary | Actual owner and cadence are read and displayed; the later standing maintainer ruling also permits a last-30d note. Context enrichment is therefore optional for acceptance. Its new request scaling violates a separate mandatory rule. | Original requirement superseded by ruling; see new proposal |

Supplied execution records bind these results to production code candidate 48f22e263, unchanged through 60d6749aa for relevant source. The task reports the focused overview unit tests, three page journeys and the numerical Bifrost integration case passing. Assertions were inspected directly, rather than inferred from test names. The earlier rejection of a separate Model UNION partial-source fallback finding is carried forward: that was one telemetry section, and independent Drift/declaration sections remain available.

## Actual query inventory

Counts are logical Bifrost queries issued per load, not stream messages, SQL scan branches or Card requests. Each rows call in overview.ts becomes one nodeExecutor bifrost.query operation, one authenticated Bifrost stream, and one query execution through the existing server/Oracle owner. There is no extra overview-specific server query or refresh BFF.

| Route and state | Bifrost queries per load | Population and additional reads |
|---|---:|---|
| Tenant Home with listed Services | 3 | Observe spans over 1h; verification results over 6h; root-span activity of shown Service UIDs over 6h. Inventory and Service listing are separate Card operations; at most one set-filtered Verifier naming list. |
| Home with empty or refused Service listing | 2 | Observe and verification still execute; no activity SQL for empty UID set. |
| Home without server-backed session | 0 | Early return. |
| Exact readable Service Overview | 4 | Verification results, spans, logs and Gateway calls over 6h. All four start concurrently. At most one filtered Verifier list for names absent from bindings. |
| Exact readable Model Overview | 2 | Drift results/output join over 30d; one spans/logs/metrics UNION ALL telemetry read over 6h. At most one filtered Verifier list plus n distinct owner-Service GETs, where n is capped at five. |
| Exact readable Data Overview with baseline Verifier UIDs | 1 | Drift join over 30d filtered to baseline-reader Verifier UIDs. No owner-Service reads. |
| Data Overview without baseline readers | 0 | Drift returns explicit empty before SQL. |
| Invalid, missing or denied exact Card | 0 | Reference validation or header gate stops dependent reads. |
| Selected Versions, YAML or Files tab | 0 | Early tab branches perform Card/artifact reads only. |
| Other Card kinds on the touched detail route | 0 | Existing Card/declaration/relationship/Prompt/Verifier panels perform no overview Bifrost read. |
| New cards/artifact BFF | 0 | Existing authorized download planning and bytes, no Bifrost query. |

Per interaction: hover, copy, scrolling, responsive changes, relative-time ticks and mode changes issue no overview query. Versions/YAML/Files selection issues zero Bifrost queries; return to Overview, reload or exact-version selection repeats the target page count. Component/relationship navigation executes the destination's count. Open in Query constructs SQL and typed binds without another source-page query; submitting or rerunning there invokes the existing Query owner once per run. Verify/Observe links cause no additional source-page query. The download action issues no Bifrost query. No polling or overview refresh endpoint was added.

All new scan occurrences were independently checked: verification uses ended_at bounds; Home/Service spans use start_time_unix_nano bounds; logs use their signal time; Gateway uses started_at; every Model UNION branch uses its own time column; both drift join sides use ended_at bounds. Lower bounds are inclusive and upper bounds exclusive. Workload, subject and Verifier populations use bound values. Tenant separation is physical-table binding from the authenticated caller, not a missing SQL tenant-column predicate. This change does not alter that server binding.

Aggregation remains SQL-owned: exact verdict counts and requested grouping sets, whole-range exact percentiles, root activity, per-call tokens and per-currency costs. Decoding grouping sets and formatting values do not reaggregate the populations. Home Observe and Service activity share a table but have different ranges/populations; combining them would not remove a duplicate same-population query. No duplicate same-range Gateway scan remains. Independent Bifrost reads use Promise.all, and Home's previously unrelated inventory/Observe wait is removed.

The regression test at ui-pages.test.ts:1625–1730 protects normal 3/4/2/1 counts, Verifier filtered naming, selected Service SQL/binds and Home scheduling. It checks a time-predicate regex per SQL; that regex alone does not prove every joined or UNION scan is pruned, so the source audit above is necessary. Its one-owner Model fixture does not prevent owner-lookup N+1. No separate missing-test finding is needed beyond the concrete new owner-lookup defect.

## New proposal: owner-context request fan-out

FIND-TASK-001-17 proposed as VIOLATION, independently source-checked by the validator. The retained finding is recorded once in findings-validation.md.

At subject-host.ts:83–88, Model drift context deduplicates workload UIDs, then maps each to cards.get_by_uid. node.ts:92–95 executes a separate authenticated GET for each; node.ts:133 batches with Promise.all rather than sending a set-oriented server request. A Model reused by multiple Services with drift in the range therefore adds one request for every owner. The cap of five bounds the N+1 without removing it. The one-owner regression fixture at ui-pages.test.ts:1726 asserts only one GET and conceals scaling. The task's audit lists up to five GETs but subsequently claims no per-row reads.

This is newly introduced by the binding-context remediation, not a reopening of the fixed Verifier naming path. It violates the packet's explicit instruction to remove N+1 on UI routes reading Bifrost. The smallest authorized correction is to delete optional per-owner enrichment and use the standing accepted last-30d treatment. If context is retained, it must use an existing or minimally extended set-oriented server owner that preserves authorization; a generic batch framework or new public API is not required merely to preserve optional presentation. Update query-count assertions with several distinct workload owners and correct the task audit. The five-owner cap's omitted context is not retained as a separate product promise.

## Execution and scope limits

No Cargo command was run by this specialist. The orchestrator reports the repository Postgres wrapper cannot access Docker and this checkout has no UI node_modules. These setup limitations do not invalidate credible supplied evidence and are not product findings. No production source or tests were changed.

No new wait was added inside Oracle, Scribe ingest, direct verification or Gateway execution. The changed waits are UI analytical streams and Card reads through existing owners. There is no new PostgreSQL write, Scribe flush, object-store or Vault wait on those engines' hot paths. No benchmark was requested or imposed.
