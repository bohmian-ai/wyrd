# TASK-004 R2: prove old live objects remain in current storage

Status: ready for caller-owned implementation scheduling.
Contract: SPEC-wyrd-ui-refresh approved revision 4, REQ-016; implementation-plan.md hard rule 2.
Original task: changes/active/wyrd-ui-refresh/tasks/TASK-004-usage.md.
Prior remediation: review/uiperf-004-r1/TASK-004-R1-object-scan-proof.md.
Base: ea8f60ea19f586a800f8f8a9b4e098ac030947d3.
Prior candidate: e0d665e94dd3b06af5a9942718f33eb7fa21eabb.
Reviewed candidate: 6523e75d9c810b5d5ea0930c1156704728a4472a.
Finding: UIPERF-004-2, partially closed EVIDENCE_GAP, detailed once in findings-validation.md.

## Outcome and remaining gap

When an administrator opens Usage for a month after an object's completion, current storage must still include that live object. Changing the selected ingress month must not redefine current storage. The audit and R1 remediation explicitly require a completion in an old recorded_at partition and exact totals.

The candidate now proves one inventory source scan through the real Oracle physical plan. Existing tests also prove current-time replay/deletion/unowned-object totals. The added report-range equality assertion uses current custom-table storage, while TASK-004-usage.md:506 expressly discloses that no old-partition object completion is exercised. Source SQL without a time predicate cannot replace the missing real-dependency discovery/result proof. No production defect is demonstrated.

## Correction boundary

Extend the existing inventory/Usage real-server test boundary with a supported historical inventory fixture. Reuse existing fixture mechanisms and ObjectInventory/Oracle/report owners; do not introduce a second query planner, time framework or accounting owner. Establish that a live completion actually occupies an older recorded_at partition outside a selected ingress month. Assert its exact nonzero contribution to current object storage and preserve that contribution when selecting another month. Keep unrelated storage deterministic or assert the exact object contribution so incidental current-table bytes cannot satisfy the test.

Preserve the existing physical-plan and report-query-count pins, exact replay deduplication, path/Card deletion precedence, unowned-object handling, tenant isolation and per-query authority/audit. No production SQL change is required unless this scenario demonstrates a defect; any demonstrated correction belongs at the existing shared owner.

Non-goals: new behavior, caches, materialized views, new frameworks, another durable measure, selected-month filtering of current inventory, benchmarks, broad browser/SDK suites or unrelated cleanup.

## Observable closure

| Finding / authority | Scenario and observable result | Proof boundary |
| --- | --- | --- |
| UIPERF-004-2; audit:84-86; R1 closure scenario 2; REQ-016 | A live object has a completion in an older recorded_at partition outside the selected Usage month. Its exact bytes remain in current storage across different selected ingress months. Removing the historical object from the read must fail the assertion. | Existing real-server inventory/Oracle fixture and actual Usage report consumer; reuse assertions across existing tests where sufficient. |
| UIPERF-004-2; hard rule 2 | Existing one logical source / published-plus-live physical-plan assertions and one object-total statement remain green; existing deletion/replay semantics remain covered. | Existing focused plan/deletion and scribe Usage count tests; no replacement with SQL-text matching. |

Find the owning mise tasks first. Record the exact focused nextest selector for every added or changed test, through mise and the repository-managed Postgres setup. Existing relevant selector: mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::deleted_objects_survive_completion_replay)'. For report assertions use the exact affected scribe test selector under the existing journey profile and setup. Run only affected checks and applicable format/lints; no codegen work is expected without a contract change.

Update the original task's performance-remediation evidence row with the actual historical fixture, assertions, focused command and result. Preserve honest prior execution records and the measured before/after table. This correction requires missing proof, not a new latency experiment or production churn.
