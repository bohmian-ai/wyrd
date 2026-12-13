# TASK-001 R5 offline review

**FIX_REQUIRED** for [revision 1](../../spec.md), [TASK-001](../../tasks/TASK-001-server-citation-index.md) and [R5](../offline-821618f444/TASK-001-R5-write-admission.md). Findings 1–19 close. [FIND-001-20](findings-validation.md) requires [R6](TASK-001-R6-staged-cleanup.md).

Candidate `58760637ef900dd9fa183006d2e34c43cadb6425`, prior `821618f444ba048c9928352d26bcaf9c328f68c8`, cumulative base `7583880a48539519a6f202cf4afb644251ed9981`. The committed Rust diff matches the R5 evidence digest.

Two fresh Astra 6.3 medium reviewers examined the change. The [lifecycle specialist](invariant-review.md) traced writer ownership, transfer, cancellation and cleanup and separately validated the extraction case. The [validator](findings-validation.md) checked the specialist's finding, shared implementation, affected callers, diagnostics and prior coverage. These assignments cover the changed owner and concurrency boundary. Prior review covers unchanged clients, parsers, authorization and persistence.

The [reconciled matrix](findings-validation.md#reconciled-coverage) is the verdict record. REQ-003 scenario 3 fails the process scratch invariant in `architecture/wyrd-design.md:3104–3110,3140–3142` and `architecture/bifrost-design.md:1754–1756`. Other offline rows pass. The live pilot remains deferred. Reviewers inspected 91 recorded passes and affected checks. They did not rerun suites or reproduce the cleanup race. No live, benchmark or cloud conditional-create result is claimed.

R5 fixed cancellation during admission. It introduced early unlock on a failed download. Failed deletion of temporary downloads and extracts is an earlier missed defect at the same ownership boundary. R6 is bounded to cleanup and accounting for those files. R5 adds or moves no PostgreSQL, Scribe, Bifrost, Vault, public HTTP or object storage wait. The [approved read budget](../../spec.md#boundaries-and-acceptance) still covers the index lookup on miss and conditional creation on cold success.
