---
id: TASK-002-R1
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
requirements: [REQ-001, REQ-005, REQ-030]
parent_task: TASK-002
remediates: [FIND-TASK-002-1, FIND-TASK-002-2, FIND-TASK-002-3, FIND-TASK-002-4, FIND-TASK-002-5, FIND-TASK-002-6]
---

# Correct Overview results, coverage and mock fidelity

The engineer must see the selected population's accurate latency and signal activity, its available Service descriptions, and the approved presentation and recovery action. Correct the existing Overview owners and their tests; retain its connected investigations and editable-dashboard copy.

Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-002-observe.md`.
Reviewed base: `7a875f1fb6175e4e5a22abfa48f640a7895b157f`.
Reviewed candidate: `59e35a34bc2f88e560a353f49bd48d4a43dc16e4`.
Validated diagnoses and exact source references: `findings-validation.md` in this review directory. Those findings derive from approved revision 4 and explicit maintainer/repository rules; they add no new product scope.

## Correction boundary

1. **FIND-TASK-002-1 — exact pooled latency.** `packages/ui/src/lib/observe.ts` uses approximate percentiles in ROOT_P and the Service aggregate. Unequal durations can therefore produce inexact totals, trend points, Service p95, portable query output and saved Latency panels. Use the existing supported exact aggregate at this SQL owner. Preserve deduplicated selected roots, child selection, range binding and shared chart SQL. Reuse the exact-percentile precedent already present in other page SQL; add no runtime framework.

2. **FIND-TASK-002-2 — selected groups survive bounded reads.** The logs/metrics perService query applies selection to aggregates but orders unfiltered keys before LIMIT. With more than 201 keys, an alphabetically late selected Service can disappear while its whole total remains positive. Retain selected activity ahead of unrelated choice-only keys within the existing grouped read, and present remaining truncation honestly where it affects coverage. Keep query fan-out bounded and source permissions independent. Do not add per-Service reads, unlimited selectors or new storage.

3. **FIND-TASK-002-3 — available visible descriptions.** `loadObserveOverview` consumes only the oldest 200 Service summaries and ignores continuation. A current Service outside that page loses its available description even if it is the only visible telemetry row. Reuse the existing authorized Card list/metadata filtering boundary to obtain summaries for the visible exact identities in bounded work. A necessary bounded dependent read is acceptable; revise the query-count assertion and evidence to match the corrected flow. Do not hydrate each row or sweep every historical Card page. Preserve the same-row CardSummary projection and all SDK contracts.

4. **FIND-TASK-002-4 — approved display.** Restore the mock's Error rate legend, chart marker/dash conventions, date spelling, compact counts, duration rounding/spacing and age formatting at the Overview/trend presentation boundary. Preserve non-trend shared Chart defaults and portable SQL. Use existing formatting/style mechanisms with the smallest scoped extension. Differences require an explicit maintainer ruling under the standing rule; reuse of a shared formatter alone does not authorize them.

5. **FIND-TASK-002-5 — retry action.** Restore the mock's Try again control in the unavailable state using normal reload or invalidation. It must repeat the read under the same investigation URL after store recovery. No scheduler, durable retry state or new lifecycle owner is required.

6. **FIND-TASK-002-6 — permanent behavioral test names and comments.** Remove TASK-002 prefixes from the six newly added test titles and transient scenario IDs from their added comments, retaining the useful behavioral descriptions. Update their recorded exact selectors. Keep all assertions and dependency boundaries. This requires no production behavior change or historical execution-order reconstruction; unrelated predecessor comments are outside this correction.

## Observable closure and proof

| Closure scenario | Findings / authority | Narrowest credible proof |
| --- | --- | --- |
| Ingest unequal deduplicated roots across buckets and Services; assert independently calculated exact p50/p95 for whole range, buckets, Service p95 and portable latency SQL. Saved definition uses that same corrected SQL. | FIND-TASK-002-1; REQ-005; exact-aggregate hard rule | Extend the existing real OTLP/WyrdTestServer/Bifrost loader seam in ui-library.integration.test.ts. Preserve the existing connected copy/viewer journey where affected. |
| Seed more than 201 log and metric keys, select an alphabetically late Service/environment, and observe its activity and latest timestamp rather than missing collection. Counts remain bounded; any relevant remaining truncation is explicit. | FIND-TASK-002-2; REQ-005 | Existing real query/loader seam for both source tables, plus focused presentation assertions if needed for coverage wording. |
| Register more than 200 historical Service versions, with an available described current version outside the old first page; observe only that version and verify its description is shown. | FIND-TASK-002-3; REQ-001/005 and description ruling | Existing authorized registry-plus-Overview seam; assert visible exact-identity lookup and revised bounded query-count contract. Retain projection proof without rerunning unrelated SDK journeys unless their inputs change. |
| Render representative 12,400 counts, unequal subsecond/second durations, a five-minute age and 7d dates; inspect Error rate caption and the first two line keys/markers/dashes. Compare actual production and mock in matching light/dark desktop/narrow states. | FIND-TASK-002-4; REQ-001/005 and mock hard rule | Existing component assertions in ui-pages.test.ts and focused browser captures. Preserve the current 320/390/768/1000/1440 overflow assertions. |
| Open unavailable Overview with a selected range/Service/environment; restore the source and activate Try again; results appear with the same URL context. | FIND-TASK-002-5; REQ-001/005 and approved mock control | Focused existing component/browser runner with controlled failed/recovered transport; no new recovery harness. |
| All six affected tests have behavioral names/comments, still select and run, and retain their assertions. | FIND-TASK-002-6; permanent-code/testing rules | Source inspection and actual focused execution using the confirmed renamed titles. Update task evidence with those exact commands. |

Existing runners: `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t '<confirmed behavioral selector>'`; real seam/browser commands use `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test <existing integration file> -t '<confirmed behavioral selector>'`. Confirm actual new or renamed selectors after implementation; do not claim success from a zero-test selection. Record focused assertion locations, execution outcomes and setup limits in the existing task evidence.

Run applicable `mise run ui:check`, formatting/lints and `git diff --check`. Run codegen or SDK checks only if their actual inputs change. Reuse valid native artifacts and prior unaffected proof; full journey suites and broad aggregates remain integrated-closeout work. Do not add benchmarks.

Preserve source authorization, tenant isolation, section independence, observed-root sampling labels, URL/Back context, GenAI removal, Service description wire projections and the real saved-dashboard editing flow. No migrations, new public contracts, new coordination machinery, alternate signal implementation or unrelated refactoring is requested. Historical RED is not a closure requirement.
