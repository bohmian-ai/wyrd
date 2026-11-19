---
id: TASK-003-R1
kind: remediation
status: withdrawn
spec: SPEC-verdict-response-mapping
spec_revision: 1
requirements: [REQ-004, REQ-014]
depends_on: [TASK-003]
parent_task: TASK-003
remediates: [FIND-TASK-003-1]
---

# Supply the required clean hot-path qualification

**Withdrawn 2026-11-19.** Spec revision 2 removed the L1 benchmark requirement, so FIND-TASK-003-1 has no remaining obligation.

## Outcome and subject

Make TASK-003's required performance acceptance reviewable without changing its working implementation. The missing proof is the approved spec's separate mandatory runtime qualification, not an established functional or performance defect.

Original task: `changes/active/verdict-response-mapping/tasks/TASK-003-gemini-decisions.md`.
Contract: approved SPEC-verdict-response-mapping revision 1, blob `accc94e551fead37878cbeaf1776d48c43ddf43d`.
Reviewed base: `de547542f040e18b117f7535bc18f763537aa0f9`.
Reviewed candidate: `2f71eaf34ebfb55df74c12da2252ead1855e783f`.
Review: `verdict.md` and `findings-validation.md` in this directory.

## Diagnosed gap and smallest correction

Close FIND-TASK-003-1, EVIDENCE_GAP. The spec's mandatory delivery proof at spec.md:358–364 and tasks/README.md:72–79 requires full clean verification and gateway L1 experiments, VALID results and comparison against the newest same-experiment/same-host history records. TASK-003's available evidence contains functional journeys and constructor timings, but none of these qualifying runtime records or comparisons. Acceptance therefore lacks the required hot-path regression qualification; no slowdown or runtime defect is inferred.

First locate any existing qualifying artifacts for the final candidate. If sufficient records already exist, make them available for independent review and record their identities; do not repeat equivalent work. Otherwise use the existing benchmark owners and commands on a clean immutable candidate and an appropriate quiet host:

```bash
mise run bench:l1:verification
mise run bench:l1:gateway
```

Follow benchmarks/README.md and the owning mise tasks for setup, complete experiment mode, host identity and history selection. Record the actual source/run/experiment/host identities, full clean status, VALID verdicts, newest applicable history identities and actual comparisons. If history is maintained elsewhere, obtain the real records and make them reviewable. Do not invent a baseline or substitute an older convenient reference. Report an unavailable prerequisite precisely rather than claiming closure.

The correction boundary is existing benchmark execution and evidence, with consumers being TASK-003 acceptance and later integrated review. Preserve all source behavior, public contracts, security/tenant boundaries, asynchronous recording and the reviewed empty added/moved-wait inventory. No production edits, new tests, benchmark framework, dependency, threshold, full journey-suite rerun or historical TDD repair is required by this evidence-only finding. A runtime failure discovered while executing must be diagnosed under the implementation workflow; this task does not pre-authorize a redesign.

## Observable closure scenarios

1. **Verification qualification is inspectable** — FIND-TASK-003-1; spec mandatory hot-path delivery proof supporting REQ-004/014. For the final immutable source, inspect a complete clean `bench:l1:verification` record and its actual VALID verdict. Verify all required steps/repetitions and compare with the newest same-experiment/same-host history record. Record identities, relevant measurements and comparison. A smoke, partial, dirty, interrupted or constructor-only run does not close this scenario.
2. **Gateway qualification is inspectable** — same finding and authority. Apply the same checks to `bench:l1:gateway`, including its own experiment/reference selection and VALID verdict. One engine's result cannot stand in for the other.
3. **Evidence remains bound to the reviewed subject** — same finding and authority. Confirm the source identity of both results, review the existing sanctioned-wait inventory against any intervening runtime changes, and hand the evidence back for focused independent remediation review. If runtime source changed, disclose the exact delta and qualify the final candidate; do not carry results forward without establishing applicability.

These are performance experiment scenarios, not substitute unit or integration tests. Use the existing owners' artifact verification and baseline rules; preserve TDD VIOLATED as historical process evidence. Completion requires actual qualifying records and comparison, not commands, intended future runs or a revised summary alone.
