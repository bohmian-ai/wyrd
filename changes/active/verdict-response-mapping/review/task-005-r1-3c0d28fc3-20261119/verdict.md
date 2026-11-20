# TASK-005-R1 verdict: FIX_REQUIRED

All five prior findings, **FIND-TASK-005-1 through FIND-TASK-005-5**, are closed. One independently validated blocker remains: **FIND-TASK-005-6**, the extracted-view producer's retained-memory accounting. Its complete authority, scenario, source trace, consequence and correction boundary are recorded once in [findings-validation.md](findings-validation.md#retained-validated-finding), supported by [the focused independent validation](extraction-validation.md).

The next bounded handoff is [TASK-005-R2-extracted-view-memory.md](TASK-005-R2-extracted-view-memory.md). Review does not initiate implementation or another review.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Candidate: `3c0d28fc362605c0db5f7a4d05e4904b9bfc902a`.
- Prior candidate: `cb6269a5143cf95210e88412f71cd8972080ad3d`.
- Packet import / supplied range start: `683c6a6e8341cc8c7a538826fddfd51f8d8f427c`.
- Cumulative base: `89d9638d4986d8ed833bfc99cd4ce28007afdb8b`.
- Approved authority: SPEC-verdict-response-mapping revision 7, REQ-015–020; original TASK-005 and its TASK-004 example carryover; applicable repository rules and owning Verifier, workspace/evidence and hosted-resource architecture.

[subject.md](subject.md) records navigation, authority references, original review/remediation links and exclusions. Review inspected `git diff cb6269a51 3c0d28fc3`, with `git diff 683c6a6e8 3c0d28fc3` identifying the supplied remediation changes and the cumulative range available. The packet-import commit adds reports only. Candidate HEAD remained exact. Pre-existing uncommitted design work was excluded and preserved.

## Independent coverage and reconciliation

Fresh `ponytail_rev` independently checked all prior closures, changed source and affected callers, original requirement/scenario coverage, applicable invariants and actual assertions/execution records. It owns [findings-validation.md](findings-validation.md). Its reconciled acceptance matrix is incorporated here as the single matrix: **REQ-015–018 PASS; REQ-019–020 FAIL solely for FIND-TASK-005-6**. Unchanged prior source-backed acceptance evidence remains applicable; the five prior findings are not reopened.

Fresh `extraction_validator` independently checked the new proposed finding against the producer, consumers, memory lifetime, supported null/empty JSON case and governing resource authority. Its [focused report](extraction-validation.md) confirms the blocker. No reviewer validated its own new finding; the orchestrator established the subject and records this reconciled verdict.

No additional behavior/repo/maintainer/system/domain specialist was selected for the bounded remediation: prior independent specialist coverage remains valid for unchanged classification, SDK/result projections, provenance, capture/access, tenant and recovery behavior. The remediation introduces no new persistence/security boundary or substantial owner redesign. The fresh remediation reviewer covered the changed gate, traversal flag, unit lifetime, example/mock and documentation; the newly exposed resource boundary received its separate focused validation. All selected reports are present and no expertise gap remains.

## Verification and limits

Review inspected candidate-owned source, assertions and R1 execution records. The recorded Vala, hosted/Postgres, shared-mock consumer, mock/live smoke, docs and format/lint/type results remain implementation evidence, not independently rerun suites. Reviewer and orchestrator diff checks passed. No paid calls or broad suites were launched. The earlier bare-Postgres failures were setup failures; the recorded database-wrapper rerun supplies the relevant evidence and those setup failures are not behavioral RED.

No new generated wire/schema/error contract was identified, so omission of `codegen:check` does not leave an identified R1 projection gap. Documentation generation/check evidence is recorded. This is not a fresh cumulative codegen certification. The prior scenario-8 focused-record limitation remains disclosed in the validation report; existing connected assertions and containing-file execution evidence remain usable. Full integrated gates belong to change review.

No PostgreSQL, Scribe, object-storage or Vault wait is added by R1; existing synchronous admission/refusal and tracked local blocking work remain the owners. The prior validated wait inventory and task-specific L1/retrieval-experiment waivers remain applicable. No measured throughput or general retrieval-quality claim is made.

Behavioral verification is **FIX_REQUIRED**. R1's five corrections have credible source/assertion/recorded execution proof, but the extracted-view resource invariant remains violated on a supported path. This is a **missed original defect**, already present before R1, rather than an incomplete FIND-4 fix or an R1 regression. It is reopened narrowly for the independently established zero-charge case under existing authority; the user's disclosure is not treated as a new requirement or a waiver.

TDD compliance is separate: R1 records expected RED/GREEN for its runtime corrections. The original task's historical **VIOLATED** production-before-test record remains nonblocking under prior maintainer direction and is not erased. No retroactive TDD remediation is required.

This is the first remediation review, so the two-unsuccessful-round convergence assessment is not triggered. The next scope is only the extraction producer's retained-unit accounting and its owner-level proof. No source implementation, commit, merge, push or deployment occurred.
