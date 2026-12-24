---
name: wyrd-task-review
description: Check proposed Wyrd tasks for readiness or independently verify a completed task candidate and report material findings.
---

# Wyrd Task Review

Review one slice independently against the approved contract, actual callers
and evidence. Apply [review and remediation](../../../changes/spec-driven-development.md#review-and-remediation).
An assigned reviewer stays read-only and returns to the caller without
delegating. The caller records the verdict.

## Choose the review

- **Requested readiness review.** Check proposed tasks together against the
  [task contract](../../../changes/spec-driven-development.md#task-contract).
  Verify dependency outputs required by each task, safe intermediate states
  and available proof. Trace the longest chain and check proposed
  parallel work against shared writes. Flag avoidable merge waits,
  repeated setup or proof and changes too broad to review safely.
  State the impact on the affected tasks. Return the workflow’s
  readiness result and stop. No candidate needed.
- **First candidate.** One independent reviewer checks the slice. Bring in
  a specialist only for a specific risk.
- **Fix.** Verify the finding, changed behavior and affected consumers.
  Reuse earlier conclusions where their evidence still holds.

## Pin the candidate

Read `AGENTS.md`, applicable authority, the approved scope, task, review
history and verification results. For direct work use its explicit contract.
Identify the base and commit or exact working diff, including untracked
files. Review a stable candidate. Check relevant changes on `main` and
compare fixes with the previous candidate.

## Check the slice

1. Trace assigned obligations and preserved guarantees through the actual
   diff to consumers. Check that predecessors landed and the slice works
   without later PRs. Inspect the shared owner, affected transitions,
   failure paths and newly introduced machinery.
2. Compare each claim with the real trigger, independent expected result,
   assertion or artifact, command, revision and outcome. Check relevant
   fixtures, selectors and probes for lost coverage. Follow
   [assertion review](../../../AGENTS.md#testing) and
   [verification scope](../../../TESTING.md#which-lane-do-i-run).
   Request a missing run alone when the existing test is sufficient.
3. At affected boundaries check tenant isolation, durable state, concurrency,
   recovery and real journey behavior. For hot paths list every added or
   moved wait on PostgreSQL, Scribe, object storage or Vault and cite its
   sanctioned basis. Verify the diagnosis explains the observed failure.

## Return the verdict

Apply the [shared findings rules](../../../changes/spec-driven-development.md#review-and-remediation).
Report the pinned subject, revision, covered obligations, proof, limits and
confirmed findings. The caller [records the result](../../../changes/spec-driven-development.md#record-the-verdict-before-handoff)
before handoff. Keep CI and human approval status distinct from local PASS.
A task verdict alone never closes the change.
