# TASK-001 R4 offline review

**FIX_REQUIRED** for [revision 1](../../spec.md), [TASK-001](../../tasks/TASK-001-server-citation-index.md) and [R4](../offline-d0b85e7374/TASK-001-R4-scratch.md). Findings 1–18 close. [FIND-001-19](findings-validation.md) remains. See [R5 write admission](TASK-001-R5-write-admission.md).

Candidate `821618f444ba048c9928352d26bcaf9c328f68c8` contains implementation `520254cc56b2dc38515475730e861fa9182199f5` and its evidence. Prior reviewed snapshot `4bf3411f26fccd6019671ca57eb6a4e1b77ad32d`, cumulative base `7583880a48539519a6f202cf4afb644251ed9981`. The prior snapshot comparison isolates four Rust files. The source digest matches the tested tree.

Two independent Astra 6.3 medium reviewers applied the remediation procedure. The [lifecycle specialist](invariant-review.md) traced scratch custody and checked the validator's additional Python path. The [validator](findings-validation.md) reconciled prior acceptance, checked the specialist's download finding against session halt semantics and traced supported callers. This covers the material shared-state change. Existing reviews cover unchanged parser, client, tenancy and contract boundaries.

| Requirements and scenarios | Offline result |
| --- | --- |
| REQ-001–004, scenarios 1–3 | Scenarios 1 and 2 pass. Scenario 3 fails REQ-003 on write admission. Cancelled opens pass. |
| REQ-005–008, scenarios 4–6 | PASS on prior evidence and affected reruns |
| REQ-009–010, scenario 7 | PASS offline. Live pilot deferred. |

The [detailed matrix and authority references](findings-validation.md) cover the 81 recorded passing tests and affected checks. Reviewers inspected results and source without rerunning tests or reproducing FIND-001-19. No cloud conditional-create or live benchmark result is claimed. R4 adds or moves no PostgreSQL, Scribe, Bifrost, Vault, public HTTP or object storage wait. The [approved read budget](../../spec.md#boundaries-and-acceptance) continues to cover index reads on misses and conditional creation on cold success.

The cancelled-open defect is fixed. The remaining gap predates R4 and occurs earlier, when a worker can still change a reservation after its caller has released the writer. Both affected admissions share one correction boundary. R5 preserves the descriptor fix and existing resource limits.
