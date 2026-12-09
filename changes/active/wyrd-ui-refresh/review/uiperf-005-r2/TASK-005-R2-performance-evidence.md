---
id: TASK-005-R2
kind: remediation
status: ready
spec: SPEC-wyrd-ui-refresh
spec_revision: 6
original_task: TASK-005-gateway.md
findings: [FIND-TASK-005-11, FIND-TASK-005-12]
---

# Complete Gateway performance evidence

## Subject and outcome

Reviewed base 3956b39c8eb2146dd4f852bcab58ddf03ca5c412; candidate 358f13dfc95aa4345119689d7f4cb0076df429a4. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-005-gateway.md. Revision-6 spec preserves the revision-5 Gateway requirements. Authority is the current performance review request, implementation-plan.md hard rule 2, REQ-018/019, the original performance audit and the r1 remediation requirement. Detailed validation is in findings-validation.md beside this task.

The maintainer must be able to assess the actual Overview percentile tradeoff and the latency of saving a budget with current enforcement facts. Two evidence gaps remain; no budget correctness change is required. FIND-9 and -10, F6, cost pinning and original findings 1–8 stay closed unless a subsequent correction affects them.

## FIND-TASK-005-11: resolve the precise percentile dispute

The Overview owner still computes percentiles for groups whose percentile results are not displayed. The accepted measurements compare the retained one-scan query with a selective two-scan query and a faster no-percentile lower bound. Neither establishes that the required one-scan selective target worsens latency. Preserve these measurements and their source revisions; they are not false evidence.

At the existing lib/gateway.ts Overview query owner, either implement the audit's selective displayed-group percentile work using conventional query facilities while preserving one logical calls scan, or supply an equivalent, correct one-scan selective comparison that substantiates the dispute under the maintainer's rule. Retain the compared SQL, fixture/method, revision, actual plan/scan evidence, samples and medians so semantic equivalence and performance can be inspected. Do not assert that all single-source arrangements are impossible merely because grouping() cannot appear in one FILTER spelling. If the measured target does not worsen latency, complete the existing target rather than claim a dispute.

Closure must preserve exact decimal costs, interpolated p50/p95, independent call counts with multiple usage entries, refused/failed/empty-usage behavior, deployment pruning, separate currencies and bucket gaps. Reuse gateway.test.ts and the existing focused Overview browser journey for changed observable behavior and executed query/plan proof. Do not create approximate aggregates, caches, materialized views, a new framework or a benchmark lane. This task does not prescribe a private query spelling or require production churn if adequate dispute evidence closes the gap.

## FIND-TASK-005-12: measure the final budget-save path

The implementation now correctly reconciles quotas using PATCH followed by GET /admin/gateway/views/controls?limit=1. That bounded follow-up read is accepted. The historical 179 ms median remains valid at its declared revision, but does not time the changed final path. The new table gives two HTTP requests and eight Gateway SQL statements without its two sequential waves or a final end-to-end median.

Update the original task's table to account explicitly for the final two serial owner requests, SQL/Bifrost statements including disclosed post-commit warming, two sequential waves, and focused measured end-to-end budget-save latency. Record samples, median, revision, fixture and method. Time completion of the final facts response rather than PATCH alone. Preserve historical before/after values with their revisions. No production change, PATCH response expansion or full-page refresh is required.

Keep the current request-order assertions and real-server nonzero-usage budget journey: an unsaved edit leaves current facts intact; saving the new amount returns current facts or explicit unknown, never the obsolete limit. Reuse these tests; add assertions only where needed to protect a changed behavior. A focused timing experiment supplies the missing performance evidence; no benchmark infrastructure is authorized.

## Verification and handoff

Use mise and inspect current runner definitions before execution. Reuse TASK-005's VT/BJ lifecycle and exact focused selections: gateway.test.ts for request/query assertions; ui-pages.integration.test.ts with 'reads its calls in one scan' when the query changes and 'Gateway calls' for final budget save. Record expanded commands and results in the original task. No broad journey suite or aggregate gate is required for these evidence corrections.

Run ui:check and applicable format/lint checks only if UI/query code changes. If a SQL read changes, satisfy the invoked read-budget gate with captured counts at two row sizes and large-fixture indexed plan proof, and run the affected tenant-isolation check. If a contract changes, use wyrd-spec ownership and codegen checks; a contract change is not required by this task. Preserve existing typed errors, permissions/audit, tenant isolation and durable pricing behavior. Evidence-only closure needs valid focused measurements and corrected records, not unrelated source edits or repeat broad checks.

Return immutable source identity, final accounting and measurement records for independent focused review. Implementation, commits, merges and publication remain caller-owned.
