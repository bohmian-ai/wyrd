# TASK-003A remediation re-review: FIX_REQUIRED

All five original findings are closed. One independently confirmed evidence gap remains in the maintainer-approved scenario 6: hardware sample paging lacks plan and real-Oracle scan proof, and populated association reads lack real-provider scan proof. No production defect is established by this gap.

## Subject and authority

Candidate commit: `ecd0a9a2613ff706d5c97eb8e806eb7297551a9e`, plus the maintainer-submitted working-tree overlay identified by SHA-256 in [review-subject.md](review-subject.md). Prior candidate: `036d5cef7cb2515fb27fdfa126db4e8d09bf5d46`. Cumulative base: `2fd4f9c77c7b704ad904b8676993a6a1bfc399e5`. HEAD and submitted overlay hashes matched at the final verification before this verdict; only new review reports were written. No rebase changed patch correspondence.

Approved spec revision 8, original TASK-003A, prior R1 and the maintainer's scenario 6 clarification govern scope alongside applicable AGENTS, Experiment/Bifrost/security authority and TESTING. The explicitly submitted uncommitted test is included in this decision; this is not acceptance of the commit alone. No benchmark, baseline comparison or further planning decision is required.

## Independent review and coverage

A fresh remediation reviewer checked all five closures, affected producers/consumers, lifecycle/retry/identity invariants and evidence. A separate fresh reviewer independently confirmed the new evidence gap. Prior domain/invariant specialist coverage remains applicable; no distinct new production boundary required rediscovery. Both selected reports are complete.

The single reconciled coverage matrix and closure decisions are in [findings-validation.md](findings-validation.md). Unaffected original acceptance evidence carries forward. FIND-TASK-003A-1 through -5 are CLOSED. The sole retained finding is **FIND-TASK-003A-6 — EVIDENCE_GAP**, independently confirmed in [focused-validation.md](focused-validation.md). It records incomplete explicitly approved verification, not a new product requirement.

The hardware-name aggregate and metric-history page cannot prove the actual hardware sample query's projection, producer/resource identity and timestamp keyset behavior. Existing SDK assertions prove sample results, but not its plan or scanned work. The real Oracle fixture records no hardware or associations; aggregate readback savings cannot establish narrowing of populated association history. Scenario 6's CLOSED claim and hardware omission therefore overstate the available evidence. The reviewed claims are preserved as submitted, not silently rewritten during review.

## Verification and process

The exact new Oracle test passed again with repository-managed Postgres/migrations: 1 passed. The exact production all-read-shapes plan test also passed: 1 passed. Commands and run IDs are in [verification.md](verification.md). Recorded focused regression/lint evidence was inspected and carried forward; broad suites were not rerun. Whitespace checks passed. These successful runs prove their assertions, not omitted variants.

Behavioral verification: five corrections PASS; overall acceptance remains FIX_REQUIRED for missing query proof. Remediation TDD: findings 1–5 PASS on inspected RED/GREEN records; scenario 6 is verification-only. Original scenario 7/8 TDD remains VIOLATED.

This is the first remediation re-review after initial FIX_REQUIRED. The remaining scope is incomplete agreed verification, not five unsuccessful fixes or expanding expectations. The prior verdict is historical; this is the current decision for the submitted combined subject.

## Remediation

[TASK-003A-R2-query-proof.md](TASK-003A-R2-query-proof.md) defines test-only closure using existing fixtures and query owners: populated hardware and associations, actual hardware sample plan/scan assertions and populated-association scan proof. Preserve all successful evidence and valid fixture limitations. An independent comprehension pass found no material ambiguity or new obligation.

The automatic hook rejected the initial verdict-writing command because the submitted R1 evidence still claims CLOSED and overstates hardware coverage. Those are precisely the reviewed evidence defects recorded here; changing the reviewed subject is not necessary to report them. No commit was attempted. Review did not implement, stage, commit, merge or push anything.
