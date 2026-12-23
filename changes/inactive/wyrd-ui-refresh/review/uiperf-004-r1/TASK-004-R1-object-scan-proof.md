# TASK-004 R1: pin the object aggregate's physical scan count

Status: ready for caller-owned implementation scheduling.
Contract: SPEC-wyrd-ui-refresh approved revision 4, REQ-016 and implementation-plan.md hard rule 2.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-004-usage.md.
Reviewed base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
Reviewed candidate: e0d665e94dd3b06af5a9942718f33eb7fa21eabb.
Finding: UIPERF-004-2, confirmed EVIDENCE_GAP; partially closed prior audit finding.

## Outcome and diagnosed gap

When an administrator opens Usage or changes its month, the current-storage card must execute one object-total statement with one objects source scan, while counting old live objects and honoring deletion/replay semantics. The conventional SQL rewrite is present. The required physical-plan proof is absent: inventory.rs:669-676 checks only that the SQL text mentions OBJECTS once. The implementation evidence expressly substitutes that assertion for the audit's required physical-plan scan-count assertion. A text match cannot pin optimizer/provider execution behavior.

Authority and full validation are recorded in findings-validation.md under UIPERF-004-2. No duplicate physical scan or incorrect total has been demonstrated. Do not change production SQL solely to satisfy an evidence gap.

## Correction boundary and preserved behavior

Use ObjectInventory::stored_bytes_sql and the existing Oracle/query planning test mechanisms to inspect the optimized physical plan for the actual production object-total aggregate. Assert exactly one logical objects source scan, interpreting the provider's normal published/hot representation correctly. Reuse existing fixtures and report-count instrumentation; do not add a plan-inspection framework or another accounting owner.

Keep the existing report assertion that there are two analytical statements (one ingress and one object total), and preserve single SYSTEM lookup, combined tenant-state read and joined pointer listing. Preserve tenant isolation, per-query authority/audit, exact null-Card/path/Card deletion/replay behavior and all-history current storage independent of selected usage month.

If the physical assertion reveals repeated source scans, correct that demonstrated defect at the existing shared inventory/query owner with the smallest conventional grouping/window correction. Otherwise this task requires tests and execution evidence only. Update the task's UI performance remediation row to cite the real assertion and result.

Non-goals: caches, materialized views, new frameworks, another durable measure, month filtering current inventory, speculative SQL redesign, new benchmarks, full browser/SDK suites or unrelated task cleanup.

## Observable closure and verification

| Finding / existing obligation | Closure scenario | Narrowest credible proof |
| --- | --- | --- |
| UIPERF-004-2; hard rule 2 | Plan the production object-total SQL through the existing Oracle owner; assert one objects source scan in the optimized physical plan, rather than a source-text reference count. | Focused real query-planning integration assertion using the existing provider and plan inspection mechanism. |
| UIPERF-004-2; REQ-016 current storage | Use old-partition live completions, repeated paths, path tombstones, Card-wide tombstones and unowned objects; assert exact current-storage totals. Read different selected months and assert current storage remains the same. | Reuse/extend existing inventory deletion and Usage journeys where their assertions already cover a case; add only missing data/plan assertions. |
| UIPERF-004-2; report statement target | Opening/changing the report still produces one object-total statement alongside one ingress statement, with existing PG read-count pins preserved. | Existing focused scribe Usage query-count test and affected object-total assertion. |

Find the owning mise test tasks first. Run the exact nextest selector for every added or changed test through mise with repository-managed Postgres where required. Rerun the affected inventory deletion/Usage count selectors only as needed for the chosen boundary; do not require full journey aggregates. Run applicable format/lint checks and codegen:check if a generated contract changes (none is expected). Record exact commands, assertions and results against the new candidate. Supplied execution evidence may be used during sandboxed review, but an available inadequate assertion does not close the finding.
