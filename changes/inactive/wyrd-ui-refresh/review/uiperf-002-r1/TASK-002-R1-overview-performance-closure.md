---
id: TASK-002-R1
spec: SPEC-wyrd-ui-refresh
spec_revision: 6
original_task: TASK-002
base: ca8ea8fcf395a95bdfe253867fec4cbf179c5b93
candidate: 15aa522e8666615c9fd6ea88b269574940a3487a
remediates: [UIPERF-002-1, UIPERF-002-2, UIPERF-002-3, UIPERF-002-5, UIPERF-002-6, FIND-TASK-002-7, FIND-TASK-002-8, FIND-TASK-002-9]
---

# Restore Overview correctness and complete performance closure

## Outcome

An engineer can build and open Overview, select a child Service without changing the approved root-based answer, obtain descriptions in one bounded lookup, copy the trends with one executed dataset, and retry without unrelated shell reads. Performance acceptance is supported by current-candidate counts and measured medians, with equivalent-workload evidence for any disputed audit target.

Authority is REQ-001/005/030, implementation-plan hard rule 2 and its conventional-UI proportionality ruling, the six original performance findings, and applicable repository/UI testing rules. The complete diagnosed evidence is in findings-validation.md; verdict.md contains the acceptance matrix.

## Correction boundary

1. FIND-TASK-002-7 / UIPERF-002-5: repair the missing bounded exact-ref lookup helper at the existing UI Card owner, packages/ui/src/lib/cards.ts, and its Overview consumer. The server cards.lookup operation already exists after the merge. Preserve exact identity matching, empty-input no-op, per-item missing/refused handling and one bounded request; do not restore Card-history paging or add per-row fetches. Run ui:check. Run the explicitly required codegen:check for the changed schemas.ts; this is an execution-evidence correction unless it exposes actual generated drift.

2. FIND-TASK-002-8 / UIPERF-002-1: correct selected Service statistics at overviewQueries and their consumers to use REQ-005's deduplicated roots of matching traces. A selected child can select its root; nested SERVER spans must not inflate requests or substitute child latency for root latency. Restrict expensive selected work before root joins/ordered aggregation while retaining cheap range-wide choices, exact pooled percentiles and independent source failures. Reuse the existing Binds.roots population owner. A task evidence assertion of a ruling cannot redefine approved behavior; a desired product population change requires separate explicit approval, not this remediation.

3. UIPERF-002-2 and UIPERF-002-3: finish conventional same-source query composition and SQL series/bucket bounds, or substantiate each disputed target with an attributable comparison of equivalent results on the same workload. Preserve exact counts and percentiles and the at-most-31 bucket correction. Identify compared SQL/revision, seed cardinalities, selected range, build/configuration and run protocol, with measured medians. Deleted harnesses or debug builds alone do not invalidate evidence, and no new benchmark machinery is required. A count reduction that changes the answer is not a valid comparison. Shared copied-trend SQL should continue using the existing analytics executor's deduplication.

4. Prior mandatory proof: add focused assertions at existing owners for actual executed counts rather than merely the number of executor batches. Test shared lookup SQL once at its owner at two input sizes, extending existing StatementCapture coverage; reuse existing large-table EXPLAIN/index tests. For copied Overview trends, execute the existing shared-owner deduplication count test together with the identical-input assertions, or add a narrow executed-statement delta to the existing saved-copy journey. Exercise scoped Try again navigation and count no additional session/principal shell requests; use conventional existing transport/browser interception where appropriate, without a new fault-injection framework.

5. FIND-TASK-002-9: update the UI performance remediation tables to the final tested candidate. Distinguish backend HTTP operations, domain SQL/Bifrost statements and known registry transaction/setup overhead; record sequential waves and measured median latency for the requested load/interaction cases. Resolve the contradictory after=5+3/identical Card wave entries when source uses one lookup. Historical results may remain labelled with their actual revision; they cannot serve as measurements of different code.

Affected consumers are Overview charts/totals/Service rows, saved copies and Open in Query, descriptions, and the scoped retry route. Preserve tenant-bound Oracle execution, TenantConn/RLS, authorization and nonblocking audit, existing save durability, independent section errors, URL/range behavior and working investigative links. Do not reopen unrelated Verify or dashboard-layout product work.

Non-goals: caches, materialized views, new frameworks, new durable state, recovery protocols, approximation, new public surfaces, broad refactors, benchmark infrastructure, or source edits solely to manufacture historical RED evidence. UIPERF-002-4's indexed correction remains closed; rerun its focused checks only where affected.

## Observable closure scenarios

| Scenario and existing mapping | Required observable assertion | Cheapest credible proof and runner |
|---|---|---|
| Missing helper and schema gate; FIND-TASK-002-7; REQ-030 | Current package and host build, types and UI tests pass; required codegen check completes with no unexplained generated drift. | mise run ui:check; mise run codegen:check. Record full candidate identity, commands and outcomes. |
| Selected child among many unrelated Services; UIPERF-002-1 / FIND-TASK-002-8; REQ-005 S01a/S01b/S02b | Deduplicated parent roots supply requests/errors/exact p95; multiple nested entry spans do not inflate the answer. Choices remain available. Plan proves unrelated exact aggregation/join work is excluded, or an equivalent-workload measured dispute is established. | Extend existing real SDK/WyrdTestServer Overview seam in src/lib/ui-library.integration.test.ts; repository Postgres wrapper, WYRD_UI_INTEGRATION=1 and focused vitest selector. Inspect actual EXPLAIN at that owner. |
| Populated, empty and filtered Overview, including large environment cardinality and a long absolute range; UIPERF-002-2/003 | Pin actual source requests/statements and bounds at contrasting sizes; exact top-series/Other counts and pooled percentiles remain correct. A retained higher count/bound needs attributable same-answer latency evidence under the maintainer's dispute rule. | Existing Overview unit/transport seams plus real-source library tests through the same wrapper. Use focused selectors, not a new suite or benchmark lane. |
| Execute the saved Overview copy; UIPERF-002-2; REQ-005 S03a | All three persisted panels receive correct results from one unique executed analytical statement, not merely three equal query definitions. | Existing shared-owner deduplication count test plus identical-input/result assertions, or a narrow count delta in the existing real-server save/execute journey; repository Postgres wrapper. |
| Description lookup with zero, small and crowded identity sets; UIPERF-002-5 | Empty input sends no lookup. Nonempty inputs send one bounded exact-ref lookup. Shared SQL StatementCapture asserts one SELECT at small and 600-ref sizes; no history/per-row fan-out, exact descriptions and tenant isolation remain. | Existing loader/executor tests and shared SQL lookup pg_tests; reuse the 600-ref large-table EXPLAIN. Confirm actual exact nextest names and run focused selections under mise with repository Postgres. Do not duplicate shared SQL tests in callers. |
| Try again with the current selection; UIPERF-002-6; REQ-005 S04a | Only Overview data reruns; additional /auth/browser/session and /principals/me request counts are zero, and the resulting page preserves context and working sections. | Focused existing browser/transport navigation test; count emitted requests across the click. Component invalidate assertions remain useful but are not sufficient for this audit target. |
| Final load/interaction evidence; FIND-TASK-002-9 and original audit | Before/after request, statement, wave and median-latency rows describe the actual compared code and match the executable count assertions. Any dispute compares equivalent populations/results. | Bounded measurements over existing real-server fixtures; one warm-up and a stated repeated-run median protocol. Record attribution and results in the task evidence, with no new benchmark framework. |

Run the narrowest affected SQL format/lint and focused tests after code changes; run exact selectors for each named test. Broad journey suites and aggregate gate remain integrated change-review work. Fix current failures at their owner; do not weaken tests, waive counts, or add production changes for an evidence-only gap.
