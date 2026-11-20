# TASK-005-R2 verdict: FIX_REQUIRED

R2 fixes retained extracted-unit charge sizing and initial admission, including the supported null/empty JSON case. **FIND-TASK-005-6 remains open** because a concurrent evidence reader can retain those units after invalidation drops the registered view's sole memory charge. The retained finding is recorded once in [findings-validation.md](findings-validation.md), with the fresh focused independent confirmation in [lifetime-validation.md](lifetime-validation.md).

The bounded next handoff is [TASK-005-R3-extracted-reader-lifetime.md](TASK-005-R3-extracted-reader-lifetime.md). Review initiates neither implementation nor another review.

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verdict-response-mapping`.
- Candidate: `48115fed52fe1dbb4982e65c3eb1952a7d766a0d`.
- Prior reviewed candidate: `3c0d28fc362605c0db5f7a4d05e4904b9bfc902a`.
- Cumulative base: `89d9638d4986d8ed833bfc99cd4ce28007afdb8b`.
- Contract: approved SPEC-verdict-response-mapping revision 7, original TASK-005, and TASK-005-R2; existing shared hosted-resource architecture and applicable repository rules.

[subject.md](subject.md) records navigation, authority and exclusions. Review reads `git diff 3c0d28fc3 48115fed5` directly, retaining the cumulative source as context. HEAD remained the exact candidate. The two pre-existing maintainer design files were excluded and untouched; only reports and the follow-up remediation task were written under this new review directory.

## Independent coverage and reconciliation

Fresh `ponytail_rev` owns the independent remediation review, including original finding closure, changed code, affected callers/consumers, applicable invariants, retained evidence, and requirement coverage. Its single reconciled coverage matrix in [findings-validation.md](findings-validation.md#reconciled-acceptance-matrix) is incorporated here: **REQ-015–018 PASS; REQ-019–020 FAIL solely for the remaining FIND-TASK-005-6 lifetime branch**. Findings 1–5 remain closed. No unchanged area was reopened beyond the extraction representation and its affected readers.

Fresh `lifetime_validator` independently validated the proposed incomplete closure against the actual concurrent model-tool loop, hosted dispatch, reader custody, invalidation and ByteCharge release. Its focused report confirms the same existing resource obligation and correction owner. No reviewer validated its own new proposal; the orchestrator records the reconciled decision without acting as an acceptance reviewer.

No additional behavior/repo/maintainer/system/domain specialist was selected: this bounded private ownership fix changes no persisted, security, tenant, provider, SDK, schema or export contract and introduces no substantial owner redesign. Prior independent coverage remains valid for unchanged boundaries. The material retained-memory lifecycle question received its own fresh focused validator. Both selected reports are present; no required expertise gap remains.

## Verification and limits

The remediation reviewer independently reran four exact pure Workspace tests, all passing: the new retained extracted-unit charge test, the updated extraction memory/scratch test, the extraction original-page/freshness regression, and the retained input-unit lifetime regression. Exact selectors and results are in its report. These establish corrected sizing, admission and unchanged tested regressions; none retains an extracted-view reader across invalidation, so they do not refute the confirmed lifetime defect. The independent validator's concurrency/lifetime conclusion is source-backed; no runtime interleaving reproduction was performed.

Candidate-owned R2 records additionally report 46 hosted tests through the Postgres wrapper, format/lint success and expected RED/GREEN. Those are implementation evidence, not newly rerun broad gates. Review ran no Postgres-backed tests, live provider calls, benchmarks, code generation or broad integrated suite. No changed generated-contract input was identified; this review does not certify fresh cumulative codegen. Prior scenario-8 focused-record limits and prior source-backed connected execution evidence remain disclosed and applicable. Orchestrator and reviewers checked immutable HEAD and clean candidate diff formatting.

R2 adds or moves no PostgreSQL, Scribe, object-storage or Vault wait. It changes the size of existing immediate process-memory admission and RAII release; existing local extraction/read work stays on the tracked blocking route. Prior sanctioned-wait inventory and task-specific L1/retrieval-experiment waivers remain in force. No measured throughput or generalized retrieval-quality claim is made.

Behavioral verification is **FIX_REQUIRED**. R2 records expected behavioral RED before production changes and GREEN afterward; this is recorded R2 TDD compliance, distinct from reviewer reruns. The original task's historical **VIOLATED** production-before-test history remains nonblocking under prior maintainer direction and is not erased. No historical RED recreation or production churn is requested.

## Convergence

This is the second unsuccessful remediation review. R1 closed findings 1–5 and exposed missed original FIND-TASK-005-6. R2 corrects that finding's sizing and admission but incompletely addresses the already required reader lifetime. The remaining gap predates R2; it is neither a fix-induced regression nor an expanding product expectation. The common cause is separate ownership of shared units and their sole charge. R3 is confined to preserving shared custody through invalidation and last-reader release, with deterministic owner-level proof. The original task and unrelated boundaries are not restarted.

No source implementation, commit, push, merge or deployment occurred.
